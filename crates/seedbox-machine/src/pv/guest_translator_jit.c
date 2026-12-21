/* Generated code published while other threads are executing it.
 *
 * This is the shape a managed runtime reaches: one thread writes
 * instructions into a page other threads are calling, signals arrive while
 * it happens, pages are mapped, executed and unmapped, and processes are
 * created in the middle of all of it. The translator may hold compiled
 * copies of those bytes, so a cached translation entered after a
 * publication is a stale translation. The guest has one processor and no
 * kernel preemption, and a userspace spin advances no simulated time at
 * period 0, so every loop here either blocks in Linux or yields; those
 * yields are also the only places a peer can run, which is exactly where a
 * stale translation would be entered.
 *
 * Determinism under concurrency comes from making every observation exact
 * rather than from fixing the schedule, which changes with the period:
 *
 *  - Handshake phase. Each of two lanes has a writer that publishes
 *    monotone version numbers into its own slot and an executor that keeps
 *    calling it. The executor reads the published version before the call
 *    and after it; a correct machine can only answer with a value between
 *    the two, so an older value after a publication is a failure, however
 *    the two threads interleaved. The last version is published last, so
 *    the highest value any executor sees is exactly the round count. A
 *    signaller paces the rounds: it waits for each publication, sends one
 *    signal to that lane's executor, and waits for the handler to
 *    acknowledge it before the writer's next round, so every signal lands
 *    on a thread that is calling freshly published code.
 *
 *  - Storm phase. Both writers republish each slot alternately as two
 *    different byte sequences that return the same value, so every
 *    publication really changes the bytes while the only correct answer
 *    stays the slot's own value, whatever the interleaving. A mapper maps,
 *    publishes into, calls and unmaps its own page, so freed addresses are
 *    reused under live executors. Meanwhile the main thread creates
 *    processes: `fork` and `execve`, `vfork` and `execve`, `posix_spawn`,
 *    a `fork` child that patches and calls code in its own copy of the
 *    page, and a `vfork` child that exits without executing anything.
 *
 * Counts that race are accumulated and checked, never printed. The report
 * line carries only the check count and the number of named skips, so the
 * same binary at period 0 (no translation), period 1, 2, 97 and the largest
 * period must print identical bytes. The readiness marker before the
 * metered work is there for the host's mid-run checkpoint, and the
 * statistics prctl is the counter oracle. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#if defined(__aarch64__)
#include "dynamic.h"
#define STAT_COMPILED 2
#define STAT_DEBITS 14
#else
#include "amd64.h"
#define SB_STATS SB_AMD64_STATS
#define SB_STATS_BYTES SB_AMD64_STATS_BYTES
#define STAT_COMPILED 1
#define STAT_DEBITS 7
#endif

static int failures, checks, skips, active;

static void check(const char *what, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, "JIT FAIL %s\n", what);
        failures++;
    }
}

/* A facility this kernel does not offer. Named on the console and counted in
 * the report, so a missing one can never read as a pass. */
static void skip(const char *what)
{
    skips++;
    fprintf(stderr, "JIT SKIP %s (errno=%d)\n", what, errno);
}

/* A broken prerequisite of the fixture, not a translator result. */
#define require(test) do { if (!(test)) { \
    fprintf(stderr, "jit prerequisite at line %d failed, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

static uint64_t stats_values[SB_STATS_BYTES / 8];
static int stats(void)
{
    int rc = prctl(SB_STATS, stats_values, sizeof(stats_values), 0, 0);
    require(!rc || errno == EINVAL);
    return !rc;
}

/* Compilations are counted for the whole address space, so the main thread
 * can read a floor that the executor threads contributed to. */
static uint64_t counter(unsigned index)
{
    if (!active)
        return 0;
    require(stats());
    return stats_values[index];
}

enum { LANES = 2, LANE_SLOTS = 31, STRIDE = 16, SEQUENCE = 12, CHILD_SLOT = 63 };
enum { ROUNDS = 128, CALLS_PER_ROUND = 16, CALLS_PER_YIELD = 8, LIFETIMES = 256 };
/* A round whose signal never arrives is a hang, so the handshake cap is a
 * prerequisite failure. The storm's writers and executors are free running
 * and simply stop at theirs; that they ran while the processes were created
 * is checked separately, so a short budget cannot pass quietly. */
enum { ROUND_CAP = 4096, STORM_BUDGET = 8192 };
/* One for each of fork+exec, vfork+exec and posix_spawn. */
enum { EXEC_CHILDREN = 3, PATCH_CHILDREN = 2 };

static unsigned char *jit;
static size_t page_size;

/* Two byte sequences that return the same value. Alternating between them
 * changes the bytes at every publication while leaving exactly one correct
 * answer, and every byte-wise mixture of the two is still a valid return. */
static void emit(unsigned char *w, unsigned value, int alternate)
{
#if defined(__aarch64__)
    uint32_t code[3];
    code[0] = 0x52800000u | ((value & 0xffffu) << 5); /* movz w0, #value */
    code[1] = alternate ? 0xd503201fu /* nop */ : 0xd65f03c0u /* ret */;
    code[2] = 0xd65f03c0u;
    memcpy(w, code, sizeof(code));
#else
    unsigned char code[8];
    uint32_t word = value;
    code[0] = 0xb8; /* mov $value,%eax */
    memcpy(code + 1, &word, 4);
    code[5] = alternate ? 0x90 /* nop */ : 0xc3 /* ret */;
    code[6] = 0xc3;
    code[7] = 0xc3;
    memcpy(w, code, sizeof(code));
#endif
}

static void publish(const unsigned char *w, size_t length)
{
#if defined(__aarch64__)
    for (size_t i = 0; i < length; i += 4)
        __asm__ volatile("dc cvau, %0" :: "r"(w + i) : "memory");
    __asm__ volatile("dsb ish" ::: "memory");
    for (size_t i = 0; i < length; i += 4)
        __asm__ volatile("ic ivau, %0" :: "r"(w + i) : "memory");
    __asm__ volatile("dsb ish\nisb" ::: "memory");
#else
    (void)w;
    (void)length;
    __asm__ volatile("" ::: "memory");
#endif
}

/* A peer completed its publication before it released us; synchronize this
 * instruction stream with it. */
static void synchronize(void)
{
#if defined(__aarch64__)
    __asm__ volatile("isb" ::: "memory");
#endif
}

static int invoke(void *x)
{
    int (*volatile function)(void) = x;
    return function();
}

static void *slot_of(unsigned index)
{
    return jit + (size_t)index * STRIDE;
}

static void futex_wake(volatile uint32_t *word)
{
    syscall(SYS_futex, word, FUTEX_WAKE_PRIVATE, INT32_MAX, NULL, NULL, 0);
}

static void futex_wait_while(volatile uint32_t *word, uint32_t value)
{
    while (__atomic_load_n(word, __ATOMIC_ACQUIRE) == value)
        syscall(SYS_futex, word, FUTEX_WAIT_PRIVATE, value, NULL, NULL, 0);
}

static void publish_word(volatile uint32_t *word, uint32_t value)
{
    __atomic_store_n(word, value, __ATOMIC_RELEASE);
    futex_wake(word);
}

/* ---- Handshake phase. */

struct lane {
    volatile uint32_t version;   /* the writer's last published version */
    volatile uint32_t handled;   /* signals this lane's handler acknowledged */
    volatile pid_t executor;     /* the thread the signaller aims at */
    uint32_t index;              /* the lane's number */
    uint64_t bad, calls;         /* the executor's own counters */
    uint32_t low, high;          /* the range of values it observed */
};

static struct lane lanes[LANES];
static volatile uint32_t ready;
static volatile uint32_t handler_bad;

static void on_signal(int sig, siginfo_t *info, void *context)
{
    (void)context;
    if (sig != SIGUSR1 || info->si_code != SI_TKILL)
        __atomic_add_fetch(&handler_bad, 1, __ATOMIC_RELAXED);
    pid_t self = (pid_t)syscall(SYS_gettid);
    for (unsigned k = 0; k < LANES; k++)
        if (lanes[k].executor == self) {
            __atomic_add_fetch(&lanes[k].handled, 1, __ATOMIC_RELEASE);
            futex_wake(&lanes[k].handled);
            return;
        }
    __atomic_add_fetch(&handler_bad, 1, __ATOMIC_RELAXED);
}

static void arrive(void)
{
    __atomic_add_fetch(&ready, 1, __ATOMIC_RELEASE);
    futex_wake(&ready);
}

static void await_all(uint32_t count)
{
    while (__atomic_load_n(&ready, __ATOMIC_ACQUIRE) < count)
        futex_wait_while(&ready, __atomic_load_n(&ready, __ATOMIC_ACQUIRE));
}

static void *lane_writer(void *argument)
{
    struct lane *lane = argument;
    unsigned char *slot = slot_of(lane->index * 32);
    arrive();
    await_all(2 * LANES + 1);
    for (uint32_t round = 1; round <= ROUNDS; round++) {
        emit(slot, round, (int)(round & 1));
        publish(slot, SEQUENCE);
        publish_word(&lane->version, round);
        /* One acknowledged signal per round keeps the executor alive and
         * the signaller in step without timing anything. */
        futex_wait_while(&lane->handled, round - 1);
    }
    return NULL;
}

static void *lane_executor(void *argument)
{
    struct lane *lane = argument;
    void *slot = slot_of(lane->index * 32);
    lane->executor = (pid_t)syscall(SYS_gettid);
    lane->low = UINT32_MAX;
    arrive();
    await_all(2 * LANES + 1);
    for (uint32_t round = 1; round <= ROUNDS; round++) {
        futex_wait_while(&lane->version, round - 1);
        /* The writer's publication completed before it released us. */
        synchronize();
        /* A fixed run of calls, then more until this round's signal has been
         * acknowledged, so the signal lands on a thread that is executing
         * freshly published code rather than waiting inside Linux. */
        for (uint32_t n = 0; n < CALLS_PER_ROUND ||
             __atomic_load_n(&lane->handled, __ATOMIC_ACQUIRE) < round; n++) {
            require(n < ROUND_CAP);
            uint32_t before = __atomic_load_n(&lane->version, __ATOMIC_ACQUIRE);
            uint32_t got = (uint32_t)invoke(slot);
            uint32_t after = __atomic_load_n(&lane->version, __ATOMIC_ACQUIRE);
            lane->calls++;
            if (got < before || got > after)
                lane->bad++;
            if (got < lane->low)
                lane->low = got;
            if (got > lane->high)
                lane->high = got;
            if (n % CALLS_PER_YIELD == CALLS_PER_YIELD - 1)
                sched_yield();
        }
    }
    return NULL;
}

static void *lane_signaller(void *argument)
{
    (void)argument;
    pid_t self = getpid();
    arrive();
    await_all(2 * LANES + 1);
    for (uint32_t round = 1; round <= ROUNDS; round++)
        for (unsigned k = 0; k < LANES; k++) {
            futex_wait_while(&lanes[k].version, round - 1);
            require(!syscall(SYS_tgkill, self, lanes[k].executor, SIGUSR1));
            futex_wait_while(&lanes[k].handled, round - 1);
        }
    return NULL;
}

static void phase_handshake(void)
{
    pthread_t threads[2 * LANES + 1];
    struct sigaction action, previous;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = on_signal;
    action.sa_flags = SA_SIGINFO | SA_RESTART;
    sigemptyset(&action.sa_mask);
    require(!sigaction(SIGUSR1, &action, &previous));
    for (unsigned k = 0; k < LANES; k++) {
        lanes[k].index = k;
        emit(slot_of(k * 32), 0, 0);
    }
    publish(jit, (size_t)LANES * 32 * STRIDE);
    uint64_t compiled = counter(STAT_COMPILED);
    for (unsigned k = 0; k < LANES; k++)
        require(!pthread_create(&threads[k], NULL, lane_executor, &lanes[k]));
    for (unsigned k = 0; k < LANES; k++)
        require(!pthread_create(&threads[LANES + k], NULL, lane_writer, &lanes[k]));
    require(!pthread_create(&threads[2 * LANES], NULL, lane_signaller, NULL));
    for (unsigned i = 0; i < 2 * LANES + 1; i++)
        require(!pthread_join(threads[i], NULL));
    require(!sigaction(SIGUSR1, &previous, NULL));

    uint64_t bad = 0, calls = 0;
    int reached = 1, advanced = 1, acknowledged = 1;
    for (unsigned k = 0; k < LANES; k++) {
        bad += lanes[k].bad;
        calls += lanes[k].calls;
        reached &= lanes[k].high == ROUNDS;
        advanced &= lanes[k].low < lanes[k].high;
        acknowledged &= lanes[k].handled == ROUNDS;
        if (lanes[k].bad || lanes[k].high != ROUNDS)
            fprintf(stderr, "JIT lane %u bad %llu calls %llu low %u high %u handled %u\n", k,
                    (unsigned long long)lanes[k].bad, (unsigned long long)lanes[k].calls,
                    lanes[k].low, lanes[k].high, lanes[k].handled);
    }
    compiled = counter(STAT_COMPILED) - compiled;
    if (active && compiled < (uint64_t)LANES * ROUNDS)
        fprintf(stderr, "JIT handshake compiled %llu\n", (unsigned long long)compiled);
    check("handshake: no executor saw a value from before a publication", !bad);
    check("handshake: every executor reached the last version", reached && calls);
    check("handshake: every executor saw the code change", advanced);
    check("handshake: one signal per lane per round", acknowledged && !handler_bad);
    /* Every published change invalidates that slot's entry, so a translated
     * run cannot have fewer compilations than published changes. */
    check("handshake: a compilation per published change",
          !active || compiled >= (uint64_t)LANES * ROUNDS);
}

/* ---- Storm phase. */

static volatile uint32_t storm_stop;
static uint64_t written[LANES], executed[LANES], mapped, storm_bad, mapper_bad;

static void *storm_writer(void *argument)
{
    unsigned k = (unsigned)(uintptr_t)argument;
    uint64_t i = 0;
    for (; !__atomic_load_n(&storm_stop, __ATOMIC_ACQUIRE) && i < STORM_BUDGET; i++) {
        unsigned index = k * 32 + (unsigned)(i % LANE_SLOTS);
        unsigned char *slot = slot_of(index);
        emit(slot, index, (int)(i & 1));
        publish(slot, SEQUENCE);
        __atomic_add_fetch(&written[k], 1, __ATOMIC_RELAXED);
        sched_yield();
    }
    if (i == STORM_BUDGET)
        fprintf(stderr, "JIT storm writer %u spent its budget\n", k);
    return NULL;
}

static void *storm_executor(void *argument)
{
    unsigned k = (unsigned)(uintptr_t)argument;
    uint64_t i = 0, bad = 0;
    for (; !__atomic_load_n(&storm_stop, __ATOMIC_ACQUIRE) && i < STORM_BUDGET; i++) {
        unsigned index = k * 32 + (unsigned)(i % LANE_SLOTS);
        uint32_t got = (uint32_t)invoke(slot_of(index));
        if (got != index) {
            if (!bad)
                fprintf(stderr, "JIT storm slot %u answered %u\n", index, got);
            bad++;
        }
        __atomic_add_fetch(&executed[k], 1, __ATOMIC_RELAXED);
        if (i % CALLS_PER_YIELD == CALLS_PER_YIELD - 1)
            sched_yield();
    }
    __atomic_add_fetch(&storm_bad, bad, __ATOMIC_RELAXED);
    if (i == STORM_BUDGET)
        fprintf(stderr, "JIT storm executor %u spent its budget\n", k);
    return NULL;
}

/* Map, publish into, call and unmap a page of its own, so addresses are
 * released and reused while the executors run. */
static void *storm_mapper(void *argument)
{
    (void)argument;
    uint64_t bad = 0;
    for (unsigned i = 0; i < LIFETIMES; i++) {
        unsigned char *p = mmap(NULL, page_size, PROT_READ | PROT_WRITE | PROT_EXEC,
                                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        require(p != MAP_FAILED);
        emit(p, i & 0xffff, (int)(i & 1));
        publish(p, SEQUENCE);
        bad += (uint32_t)invoke(p) != (i & 0xffff);
        require(!munmap(p, page_size));
        __atomic_add_fetch(&mapped, 1, __ATOMIC_RELAXED);
    }
    __atomic_add_fetch(&mapper_bad, bad, __ATOMIC_RELAXED);
    return NULL;
}

/* A child that writes and runs code in its own copy of the shared page. */
static int patch_child_body(void)
{
    unsigned char *slot = slot_of(CHILD_SLOT);
    emit(slot, 0x4d2, 0);
    publish(slot, SEQUENCE);
    if (invoke(slot) != 0x4d2)
        return 1;
    emit(slot, 0x4d3, 1);
    publish(slot, SEQUENCE);
    return invoke(slot) == 0x4d3 ? 0 : 1;
}

static int reaped(pid_t pid, int expected)
{
    int status = -1;
    if (pid < 0)
        return 0;
    while (waitpid(pid, &status, 0) != pid)
        if (errno != EINTR)
            return 0;
    if (!WIFEXITED(status) || WEXITSTATUS(status) != expected)
        fprintf(stderr, "JIT child %d status %#x, wanted exit %d\n", (int)pid, (unsigned)status,
                expected);
    return WIFEXITED(status) && WEXITSTATUS(status) == expected;
}

static char *const child_argv[] = {(char *)"/app", (char *)"child", NULL};
static char *const child_envp[] = {NULL};

/* vfork's child shares this stack frame until it execs or exits, so each
 * caller does nothing else here. */
static __attribute__((noinline)) pid_t vfork_exec(void)
{
    pid_t pid = vfork();
    if (!pid) {
        execve("/app", child_argv, child_envp);
        _exit(127);
    }
    return pid;
}

static __attribute__((noinline)) pid_t vfork_exit(void)
{
    pid_t pid = vfork();
    if (!pid)
        _exit(3);
    return pid;
}

static void phase_storm(void)
{
    pthread_t threads[2 * LANES + 1];
    int good = 0, patched = 0;
    for (unsigned index = 0; index < LANES * 32; index++)
        emit(slot_of(index), index, 0);
    publish(jit, (size_t)LANES * 32 * STRIDE);
    for (unsigned k = 0; k < LANES; k++) {
        require(!pthread_create(&threads[k], NULL, storm_executor, (void *)(uintptr_t)k));
        require(!pthread_create(&threads[LANES + k], NULL, storm_writer, (void *)(uintptr_t)k));
    }
    require(!pthread_create(&threads[2 * LANES], NULL, storm_mapper, NULL));

    uint64_t before = __atomic_load_n(&written[0], __ATOMIC_RELAXED) +
        __atomic_load_n(&written[1], __ATOMIC_RELAXED);
    uint64_t ran = __atomic_load_n(&executed[0], __ATOMIC_RELAXED) +
        __atomic_load_n(&executed[1], __ATOMIC_RELAXED);

    int wanted = 0;
    pid_t pid = fork();
    require(pid >= 0);
    if (!pid) {
        execve("/app", child_argv, child_envp);
        _exit(127);
    }
    wanted++;
    good += reaped(pid, 3);
    wanted++;
    good += reaped(vfork_exec(), 3);
    pid = -1;
    if (posix_spawn(&pid, "/app", NULL, NULL, child_argv, child_envp)) {
        skip("posix_spawn");
    } else {
        wanted++;
        good += reaped(pid, 3);
    }
    wanted++;
    good += reaped(vfork_exit(), 3);

    for (int i = 0; i < PATCH_CHILDREN; i++) {
        pid = fork();
        require(pid >= 0);
        if (!pid)
            _exit(patch_child_body());
        patched += reaped(pid, 0);
    }

    publish_word(&storm_stop, 1);
    for (unsigned i = 0; i < 2 * LANES + 1; i++)
        require(!pthread_join(threads[i], NULL));

    uint64_t after = written[0] + written[1], done = executed[0] + executed[1];
    check("storm: every call answered with its slot's value", !storm_bad);
    check("storm: map, execute and unmap lifetimes", mapped == LIFETIMES && !mapper_bad);
    check("storm: processes were created under live patching",
          after > before && done > ran && written[0] && written[1]);
    check("storm: exec and vfork children exited as asked",
          wanted == EXEC_CHILDREN + 1 - skips && good == wanted);
    check("storm: fork children patched and ran their own copy",
          patched == PATCH_CHILDREN);
    /* The parent's own page is untouched by the children's copies. */
    check("storm: the parent's slots survived the children",
          (uint32_t)invoke(slot_of(0)) == 0 && (uint32_t)invoke(slot_of(32)) == 32);
}

int main(int argc, char **argv)
{
    uint32_t settings[2] = {0};
    (void)argv;
    /* The storm phase re-executes this program as a child whose only job is
     * to exit with a known status while its parent patches code. */
    if (argc > 1)
        return 3;
    setbuf(stdout, NULL);
    long size = sysconf(_SC_PAGESIZE);
    require(size >= 4096);
    page_size = (size_t)size;
    int fd = open("/settings", O_RDONLY | O_CLOEXEC);
    require(fd >= 0 && read(fd, settings, sizeof(settings)) == sizeof(settings) && !close(fd));
    active = settings[0] != 0;
    require(stats() == active);
    uint64_t compiled = stats_values[STAT_COMPILED], debits = stats_values[STAT_DEBITS];
    require(!active || (compiled && debits));

    jit = mmap(NULL, page_size, PROT_READ | PROT_WRITE | PROT_EXEC,
               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(jit != MAP_FAILED);
    puts("DYNAMIC READY");

    phase_handshake();
    phase_storm();

    require(stats() == active);
    /* The counter oracle: an unarmed run would pass every check above. */
    require(!active ||
            (stats_values[STAT_COMPILED] > compiled && stats_values[STAT_DEBITS] > debits));
    if (failures) {
        fprintf(stderr, "JIT failures=%d of %d\n", failures, checks);
        return 86;
    }
    printf("DYNAMIC JIT %d skips %d\n", checks, skips);
    return 0;
}
