/* Code written through a data alias of an executable mapping and then
 * executed, across the lifetime of that mapping.
 *
 * A just-in-time compiler writes instructions through one mapping and runs
 * them through another, or through the same writable executable page. The
 * translator may hold a compiled copy of those bytes, so every update must
 * be observed: a cached translation entered after a publication is a stale
 * translation, and a lost update is silent wrong-answer corruption.
 *
 * One writer and one executor, fully ordered, so every call has exactly one
 * correct answer. Each case rebuilds its own backing file and mappings, as a
 * separate process would, and then runs the same oracle: 1024 updates over 64
 * slots at a 16-byte stride, each slot republished sixteen times, every call
 * returning the value just published. The cases are the mapping lifetimes a
 * runtime actually reaches: a plain shared alias, one whose descriptor is
 * closed, a writable alias mapped late, protection changes on both aliases,
 * a second mapping at a file offset, a reused descriptor number, both aliases
 * moved by `mremap`, an executable mapping replaced by another file's page,
 * a long run of unchanged calls before the first change, a private
 * copy-on-write alias beside the shared one, private and shared pages made
 * executable by one `mprotect`, a writer in another process with a pipe
 * handshake, and a trap published after the value so a signal lands between
 * the two. Two more cases are about what the translator may not assume:
 * `literal` changes no instruction at all, only the word a PC-relative load
 * reads, which lies outside the block's source bytes, and `branch` lets
 * another process retarget a direct branch whose caller is already warm.
 *
 * The fixture checks itself and prints one line of deterministic counts, so
 * the same binary at period 0 (no translation), period 1, 2, 97 and the
 * largest period must print identical bytes. The readiness marker before the
 * metered work is there for the host's mid-run checkpoint. The statistics
 * prctl is the counter oracle: it must refuse an untranslated run, report
 * growing compiled blocks and debits in a translated one, and show at least
 * one compilation per published change in the plain case.
 *
 * Nothing waits on time: the one concurrent case blocks on pipe bytes in both
 * directions, and the trap case is synchronous. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>
#if defined(__aarch64__)
#include "dynamic.h"
/* hits, misses, compilations, resets, charges, ..., debits, undefined. */
#define STAT_COMPILED 2
#define STAT_DEBITS 14
#define TRAP_OFFSET 4
#else
#include "amd64.h"
#define SB_STATS SB_AMD64_STATS
#define SB_STATS_BYTES SB_AMD64_STATS_BYTES
/* charges, compiled, hits, links, resets, draws, pieces, debits. */
#define STAT_COMPILED 1
#define STAT_DEBITS 7
#define TRAP_OFFSET 6
#endif

#define RW (PROT_READ | PROT_WRITE)
#define RX (PROT_READ | PROT_EXEC)

static int failures, checks, skips, active;

static void check(const char *what, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, "ALIAS FAIL %s\n", what);
        failures++;
    }
}

/* A facility this kernel does not offer. Named on the console and counted in
 * the report, so a missing one can never read as a pass. */
static void skip(const char *what)
{
    skips++;
    fprintf(stderr, "ALIAS SKIP %s (errno=%d)\n", what, errno);
}

/* A broken prerequisite of the fixture, not a translator result. */
#define require(test) do { if (!(test)) { \
    fprintf(stderr, "alias prerequisite at line %d failed, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

static uint64_t stats_values[SB_STATS_BYTES / 8];
static int stats(void)
{
    int rc = prctl(SB_STATS, stats_values, sizeof(stats_values), 0, 0);
    require(!rc || errno == EINVAL);
    return !rc;
}

static uint64_t counter(unsigned index)
{
    if (!active)
        return 0;
    require(stats());
    return stats_values[index];
}

/* 64 slots of 16 bytes hold the longest sequence any case emits, twelve
 * bytes, with every slot inside the first page. */
enum { SLOTS = 64, STRIDE = 16, SEQUENCE = 12, UPDATES = 1024, CALLS = 1024 };
enum { PLAIN, TRAP, LITERAL };
/* Distinct from every value the oracle publishes, so its first update to a
 * primed slot already changes that slot's bytes. */
#define PRIMED 0xa5a5
/* Sum of (uint16_t)(i * 7 + 1) for i < 1024: 7 * (1023 * 1024 / 2) + 1024.
 * No term reaches 65536, so none of them wraps. */
#define EXPECTED_SUM 3667456L

static size_t page_size;

/* `movz w0, #value; ret` or, for LITERAL, a PC-relative load of a word that
 * sits past the block's last instruction and so is not part of its source
 * bytes. TRAP publishes a breakpoint between the value and the return. */
static void emit(unsigned char *w, unsigned value, int kind)
{
#if defined(__aarch64__)
    uint32_t code[3];
    if (kind == LITERAL) {
        code[0] = 0x18000040u; /* ldr w0, [pc, #8] */
        code[1] = 0xd65f03c0u; /* ret */
        code[2] = value;
    } else {
        code[0] = 0x52800000u | ((value & 0xffffu) << 5); /* movz w0, #value */
        code[1] = kind == TRAP ? 0xd4200000u : 0xd65f03c0u;
        code[2] = 0xd65f03c0u;
    }
    memcpy(w, code, sizeof(code));
#else
    unsigned char code[SEQUENCE];
    uint32_t word = value;
    memset(code, 0x90, sizeof(code)); /* nop */
    if (kind == LITERAL) {
        code[0] = 0x8b; /* mov 0x2(%rip),%eax */
        code[1] = 0x05;
        word = 2;
        memcpy(code + 2, &word, 4);
        code[6] = 0xc3;
        word = value;
        memcpy(code + 8, &word, 4);
    } else {
        code[0] = 0xb8; /* mov $value,%eax */
        memcpy(code + 1, &word, 4);
        code[5] = kind == TRAP ? 0xcc : 0xc3;
        code[6] = 0xc3;
    }
    memcpy(w, code, sizeof(code));
#endif
}

/* A direct branch to an offset inside the same page, as a runtime's trampoline
 * is published and later retargeted. */
static void emit_branch(unsigned char *w, unsigned offset)
{
#if defined(__aarch64__)
    uint32_t word = 0x14000000u | (offset / 4);
    memcpy(w, &word, sizeof(word));
#else
    uint32_t displacement = offset - 5;
    w[0] = 0xe9;
    memcpy(w + 1, &displacement, 4);
#endif
}

/* Clean the writable alias to the point of unification and invalidate the
 * executable one, which is what a JIT does on this architecture; on AMD64 the
 * application needs nothing, which is exactly why the translator must check. */
static void publish(const unsigned char *w, const unsigned char *x, size_t length)
{
#if defined(__aarch64__)
    for (size_t i = 0; i < length; i += 4)
        __asm__ volatile("dc cvau, %0" :: "r"(w + i) : "memory");
    __asm__ volatile("dsb ish" ::: "memory");
    for (size_t i = 0; i < length; i += 4)
        __asm__ volatile("ic ivau, %0" :: "r"(x + i) : "memory");
    __asm__ volatile("dsb ish\nisb" ::: "memory");
#else
    (void)w;
    (void)x;
    (void)length;
    __asm__ volatile("" ::: "memory");
#endif
}

/* Another thread or process completed its publication before it released us;
 * synchronize this instruction stream with it. */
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

static volatile sig_atomic_t trap_expected, traps, trap_bad;
static volatile uintptr_t trap_pc;

static void on_trap(int sig, siginfo_t *info, void *context)
{
    ucontext_t *uc = context;
    int ok = sig == SIGTRAP;
#if defined(__x86_64__)
    /* INT3 saves the address after it; the application's own breakpoint must
     * reach Linux rather than being consumed as a translator exit. */
    ok = ok && (uint32_t)uc->uc_mcontext.gregs[REG_RAX] == (uint32_t)trap_expected &&
        (uintptr_t)uc->uc_mcontext.gregs[REG_RIP] == trap_pc && info->si_code == SI_KERNEL;
#else
    /* BRK saves its own address, so the handler steps over it. */
    ok = ok && (uint32_t)uc->uc_mcontext.regs[0] == (uint32_t)trap_expected &&
        uc->uc_mcontext.pc == trap_pc && info->si_code == TRAP_BRKPT &&
        (uintptr_t)info->si_addr == trap_pc;
    uc->uc_mcontext.pc += 4;
#endif
    if (!ok)
        trap_bad++;
    traps++;
}

/* The writable and executable views of one backing file, as a case holds
 * them. A case closes its own descriptor when that is the point. */
struct alias {
    int fd;
    unsigned char *w, *x;
};

static int backing(void)
{
    int fd = memfd_create("alias", MFD_CLOEXEC);
    require(fd >= 0 && !ftruncate(fd, (off_t)(2 * page_size)));
    return fd;
}

static unsigned char *mapping(int fd, int prot, int flags, size_t offset)
{
    void *p = mmap(NULL, page_size, prot, flags, fd, (off_t)offset);
    require(p != MAP_FAILED);
    return p;
}

static struct alias open_alias(void)
{
    struct alias a;
    a.fd = backing();
    a.w = mapping(a.fd, RW, MAP_SHARED, 0);
    a.x = mapping(a.fd, RX, MAP_SHARED, 0);
    return a;
}

static void close_alias(struct alias *a)
{
    require(!munmap(a->w, page_size) && !munmap(a->x, page_size));
    if (a->fd >= 0)
        require(!close(a->fd));
}

/* Publish one value and prove it took effect, which also warms the entry the
 * oracle then keeps changing under. */
static void set(const char *what, unsigned char *w, unsigned char *x, unsigned value)
{
    emit(w, value, PLAIN);
    publish(w, x, SEQUENCE);
    check(what, invoke(x) == (int)value);
}

/* Every update must be observed. Returns the compiled blocks the run needed,
 * which the plain case uses as its floor. */
static uint64_t oracle(const char *name, unsigned char *w, unsigned char *x, int kind)
{
    long sum = 0, stale = 0;
    uint64_t before = counter(STAT_COMPILED);
    traps = 0;
    trap_bad = 0;
    for (long i = 0; i < UPDATES; i++) {
        unsigned value = (uint16_t)(i * 7 + 1);
        size_t slot = (size_t)(i % SLOTS) * STRIDE;
        emit(w + slot, value, kind);
        trap_expected = (sig_atomic_t)value;
        trap_pc = (uintptr_t)(x + slot + TRAP_OFFSET);
        publish(w + slot, x + slot, SEQUENCE);
        int got = invoke(x + slot);
        sum += got;
        stale += got != (int)value;
    }
    uint64_t compiled = counter(STAT_COMPILED) - before;
    if (sum != EXPECTED_SUM || stale)
        fprintf(stderr, "ALIAS %s sum %ld stale %ld\n", name, sum, stale);
    check(name, sum == EXPECTED_SUM && stale == 0);
    if (kind == TRAP) {
        if (traps != UPDATES || trap_bad)
            fprintf(stderr, "ALIAS %s traps %d bad %d\n", name, (int)traps, (int)trap_bad);
        check("signal: one trap per update", traps == UPDATES && !trap_bad);
    }
    return compiled;
}

static void case_boundary(void)
{
    struct alias a = open_alias();
    uint64_t compiled = oracle("boundary", a.w, a.x, PLAIN);
    /* Each published change invalidates the entry for that slot, so a
     * translated run cannot have fewer compilations than changes. */
    if (active && compiled < UPDATES)
        fprintf(stderr, "ALIAS boundary compiled %llu\n", (unsigned long long)compiled);
    check("boundary: a compilation per change", !active || compiled >= UPDATES);
    close_alias(&a);
}

static void case_closed(void)
{
    struct alias a = open_alias();
    require(!close(a.fd));
    a.fd = -1;
    oracle("closed", a.w, a.x, PLAIN);
    close_alias(&a);
}

static void case_late(void)
{
    struct alias a = open_alias();
    /* Compile and warm the entry while no writable alias of the file exists
     * at all, so the first call after one appears is the interesting one. */
    emit(a.w, PRIMED, PLAIN);
    publish(a.w, a.x, SEQUENCE);
    require(!munmap(a.w, page_size));
    check("late: compiled with no writable alias", invoke(a.x) == PRIMED);
    check("late: warm with no writable alias", invoke(a.x) == PRIMED);
    a.w = mapping(a.fd, RW, MAP_SHARED, 0);
    oracle("late", a.w, a.x, PLAIN);
    close_alias(&a);
}

static void case_protect(void)
{
    struct alias a = open_alias();
    set("protect: primed", a.w, a.x, PRIMED);
    require(!mprotect(a.w, page_size, PROT_READ) && !mprotect(a.w, page_size, RW));
    require(!mprotect(a.x, page_size, PROT_READ) && !mprotect(a.x, page_size, RX));
    oracle("protect", a.w, a.x, PLAIN);
    close_alias(&a);
}

static void case_offset(void)
{
    struct alias a = open_alias();
    unsigned char *w2 = mapping(a.fd, RW, MAP_SHARED, page_size);
    unsigned char *x2 = mapping(a.fd, RX, MAP_SHARED, page_size);
    set("offset: second page", w2, x2, 29);
    oracle("offset", a.w, a.x, PLAIN);
    check("offset: the second page is unchanged", invoke(x2) == 29);
    require(!munmap(w2, page_size) && !munmap(x2, page_size));
    close_alias(&a);
}

static void case_reuse(void)
{
    struct alias a = open_alias();
    set("reuse: primed", a.w, a.x, 31);
    int first = a.fd;
    require(!close(a.fd));
    a.fd = backing();
    /* The closed number is the lowest free one, so the new file reuses it. */
    require(a.fd == first);
    unsigned char *w2 = mapping(a.fd, RW, MAP_SHARED, 0);
    unsigned char *x2 = mapping(a.fd, RX, MAP_SHARED, 0);
    oracle("reuse: the new file", w2, x2, PLAIN);
    check("reuse: the old mapping survives", invoke(a.x) == 31);
    oracle("reuse: the old file", a.w, a.x, PLAIN);
    require(!munmap(w2, page_size) && !munmap(x2, page_size));
    close_alias(&a);
}

static void case_remap(void)
{
    struct alias a = open_alias();
    set("remap: primed", a.w, a.x, PRIMED);
    void *room = mmap(NULL, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(room != MAP_FAILED);
    void *moved = mremap(a.x, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, room);
    if (moved == MAP_FAILED) {
        skip("remap");
        require(!munmap(room, page_size));
        close_alias(&a);
        return;
    }
    a.x = moved;
    room = mmap(NULL, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(room != MAP_FAILED);
    moved = mremap(a.w, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, room);
    require(moved == room);
    a.w = moved;
    oracle("remap", a.w, a.x, PLAIN);
    close_alias(&a);
}

static void case_replace(void)
{
    struct alias a = open_alias();
    set("replace: primed", a.w, a.x, PRIMED);
    int other = backing();
    unsigned char *w2 = mapping(other, RW, MAP_SHARED, 0);
    emit(w2, 19, PLAIN);
    require(mmap(a.x, page_size, RX, MAP_SHARED | MAP_FIXED, other, 0) == a.x);
    publish(w2, a.x, SEQUENCE);
    check("replace: the new file answers", invoke(a.x) == 19);
    oracle("replace", w2, a.x, PLAIN);
    require(!munmap(w2, page_size) && !close(other));
    close_alias(&a);
}

static void case_stable(void)
{
    struct alias a = open_alias();
    long stale = 0;
    set("stable: primed", a.w, a.x, PRIMED);
    for (int i = 0; i < CALLS; i++)
        stale += invoke(a.x) != PRIMED;
    check("stable: unchanged bytes keep answering", !stale);
    oracle("stable", a.w, a.x, PLAIN);
    close_alias(&a);
}

static void case_private(void)
{
    struct alias a = open_alias();
    set("private: primed", a.w, a.x, PRIMED);
    unsigned char *cow = mapping(a.fd, RW | PROT_EXEC, MAP_PRIVATE, 0);
    set("private: the copy answers", cow, cow, 19);
    /* Copy-on-write isolation in both directions. */
    check("private: the shared mapping is unchanged", invoke(a.x) == PRIMED);
    oracle("private", a.w, a.x, PLAIN);
    check("private: the copy is unchanged", invoke(cow) == 19);
    require(!munmap(cow, page_size));
    close_alias(&a);
}

static void case_mixed(void)
{
    struct alias a = open_alias();
    unsigned char *area = mmap(NULL, 2 * page_size, PROT_NONE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(area != MAP_FAILED);
    unsigned char *own = mmap(area, page_size, RW,
                              MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    require(own == area);
    /* Not yet executable: the one protection change below has to grant
     * execute permission to the shared mapping as well as the private one. */
    unsigned char *shared = mmap(area + page_size, page_size, PROT_READ,
                                 MAP_SHARED | MAP_FIXED, a.fd, 0);
    require(shared == area + page_size);
    emit(own, 19, PLAIN);
    /* One protection change over a private and a shared page. */
    require(!mprotect(own, 2 * page_size, RX));
    publish(own, own, SEQUENCE);
    check("mixed: the private page answers", invoke(own) == 19);
    oracle("mixed", a.w, shared, PLAIN);
    check("mixed: the private page is unchanged", invoke(own) == 19);
    require(!munmap(area, 2 * page_size));
    close_alias(&a);
}

static void byte_write(int fd)
{
    char c = 1;
    ssize_t n;
    do
        n = write(fd, &c, 1);
    while (n < 0 && errno == EINTR);
    require(n == 1);
}

static void byte_read(int fd)
{
    char c = 0;
    ssize_t n;
    do
        n = read(fd, &c, 1);
    while (n < 0 && errno == EINTR);
    require(n == 1 && c == 1);
}

/* The writer is another process with its own translation cache, and the
 * executor only runs a slot after the writer's publication completed. */
static void case_process(void)
{
    struct alias a = open_alias();
    int ready[2], consumed[2];
    require(!pipe2(ready, O_CLOEXEC) && !pipe2(consumed, O_CLOEXEC));
    set("process: primed", a.w, a.x, PRIMED);
    pid_t child = fork();
    require(child >= 0);
    if (!child) {
        require(!close(ready[0]) && !close(consumed[1]));
        for (long i = 0; i < UPDATES; i++) {
            size_t slot = (size_t)(i % SLOTS) * STRIDE;
            emit(a.w + slot, (uint16_t)(i * 7 + 1), PLAIN);
            publish(a.w + slot, a.x + slot, SEQUENCE);
            byte_write(ready[1]);
            byte_read(consumed[0]);
        }
        _exit(0);
    }
    require(!close(ready[1]) && !close(consumed[0]));
    long sum = 0, stale = 0;
    for (long i = 0; i < UPDATES; i++) {
        byte_read(ready[0]);
        synchronize();
        int got = invoke(a.x + (size_t)(i % SLOTS) * STRIDE);
        sum += got;
        stale += got != (int)(uint16_t)(i * 7 + 1);
        byte_write(consumed[1]);
    }
    int status = -1;
    require(waitpid(child, &status, 0) == child);
    if (sum != EXPECTED_SUM || stale)
        fprintf(stderr, "ALIAS process sum %ld stale %ld\n", sum, stale);
    check("process", sum == EXPECTED_SUM && stale == 0);
    check("process: the writer exited cleanly", WIFEXITED(status) && !WEXITSTATUS(status));
    require(!close(ready[0]) && !close(consumed[1]));
    close_alias(&a);
}

static void case_signal(void)
{
    struct alias a = open_alias();
    struct sigaction action, previous;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = on_trap;
    action.sa_flags = SA_SIGINFO;
    sigemptyset(&action.sa_mask);
    require(!sigaction(SIGTRAP, &action, &previous));
    oracle("signal", a.w, a.x, TRAP);
    require(!sigaction(SIGTRAP, &previous, NULL));
    close_alias(&a);
}

/* Only the word the load reads changes. It lives past the branch that ends
 * the block, so it is not part of the source bytes the translator compares,
 * and the rewritten load must still name the application's own address. */
static void case_literal(void)
{
    struct alias a = open_alias();
    oracle("literal", a.w, a.x, LITERAL);
    close_alias(&a);
}

/* Another process retargets a direct branch whose caller is already warm. */
static void case_branch(void)
{
    struct alias a = open_alias();
    int go[2], acknowledged[2];
    long stale = 0;
    require(!pipe2(go, O_CLOEXEC) && !pipe2(acknowledged, O_CLOEXEC));
    emit_branch(a.w, 2 * STRIDE);
    emit(a.w + 2 * STRIDE, 11, PLAIN);
    emit(a.w + 4 * STRIDE, 22, PLAIN);
    publish(a.w, a.x, 5 * STRIDE);
    for (int i = 0; i < CALLS; i++)
        stale += invoke(a.x) != 11;
    check("branch: the first target", !stale);
    pid_t child = fork();
    require(child >= 0);
    if (!child) {
        require(!close(go[1]) && !close(acknowledged[0]));
        byte_read(go[0]);
        emit_branch(a.w, 4 * STRIDE);
        publish(a.w, a.x, STRIDE);
        byte_write(acknowledged[1]);
        _exit(0);
    }
    require(!close(go[0]) && !close(acknowledged[1]));
    byte_write(go[1]);
    byte_read(acknowledged[0]);
    synchronize();
    int status = -1;
    require(waitpid(child, &status, 0) == child);
    check("branch: the publisher exited cleanly", WIFEXITED(status) && !WEXITSTATUS(status));
    stale = 0;
    for (int i = 0; i < CALLS; i++)
        stale += invoke(a.x) != 22;
    check("branch: the retargeted branch", !stale);
    require(!close(go[1]) && !close(acknowledged[0]));
    close_alias(&a);
}

int main(void)
{
    uint32_t settings[2] = {0};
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
    puts("DYNAMIC READY");

    case_boundary();
    case_closed();
    case_late();
    case_protect();
    case_offset();
    case_reuse();
    case_remap();
    case_replace();
    case_stable();
    case_private();
    case_mixed();
    case_process();
    case_signal();
    case_literal();
    case_branch();

    require(stats() == active);
    /* The counter oracle: an unarmed run would pass every check above. */
    require(!active ||
            (stats_values[STAT_COMPILED] > compiled && stats_values[STAT_DEBITS] > debits));
    if (failures) {
        fprintf(stderr, "ALIAS failures=%d of %d\n", failures, checks);
        return 86;
    }
    printf("DYNAMIC ALIAS %d skips %d\n", checks, skips);
    return 0;
}
