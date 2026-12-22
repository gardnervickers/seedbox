/* Code that is rewritten after it has run.
 *
 * A just-in-time compiler writes instructions through one mapping and runs
 * them through another, or through one writable executable page. The
 * translator keeps compiled copies of those bytes, so a copy entered after a
 * publication it does not match is a silent wrong answer.
 *
 * Most cases have one writer and one executor in strict turns, so each call
 * has one right answer. They publish to code whose writable alias was mapped
 * only after the code had been compiled, to a page moved over another that
 * had run, to a shared page beside a private copy of the same file, to a
 * literal that is not among the instructions a block was compiled from, from
 * another process through a branch that is retargeted every time, to pages
 * that come and go, and to a fork child's copy of code its parent has run.
 *
 * The last case publishes while other threads run the code. The writer counts
 * a version up before and after it stores it, so a call may answer with any
 * version that was current while it ran and with none older: a stale copy is
 * caught without fixing the schedule. The threads seldom yield, so a charge
 * can also take the processor from one between two blocks. How many calls
 * overlapped a version depends on the period, so it is printed for the reader
 * and not judged. */
#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#define SB_FIXTURE "PUBLISH"
#include "guest_translator_support.h"

#define PAGE 4096
#define RW (PROT_READ | PROT_WRITE)
#define RX (PROT_READ | PROT_EXEC)

/* Each slot of a page holds one function. */
enum { SLOTS = 64, STRIDE = 16, UPDATES = 1024 };
/* Values no update publishes. */
enum { PRIMED = 0xa5a5, OTHER = 0x5a5a };

/* Returns `value` as an immediate. */
static void emit(unsigned char *w, uint32_t value)
{
#if defined(__aarch64__)
    /* movz w0, #value; ret */
    uint32_t code[2] = {0x52800000u | value << 5, 0xd65f03c0u};
    memcpy(w, code, sizeof(code));
#else
    /* mov $value,%eax; ret */
    w[0] = 0xb8;
    memcpy(w + 1, &value, sizeof(value));
    w[5] = 0xc3;
#endif
}

/* Returns `value` from the word at offset 8, past the function's end. */
static void emit_literal(unsigned char *w, uint32_t value)
{
#if defined(__aarch64__)
    /* ldr w0, .+8; ret */
    uint32_t code[2] = {0x18000040u, 0xd65f03c0u};
    memcpy(w, code, sizeof(code));
#else
    /* mov 2(%rip),%eax; ret */
    static const unsigned char code[] = {0x8b, 0x05, 2, 0, 0, 0, 0xc3};
    memcpy(w, code, sizeof(code));
#endif
    memcpy(w + 8, &value, sizeof(value));
}

/* Jumps `offset` bytes forward. */
static void emit_branch(unsigned char *w, uint32_t offset)
{
#if defined(__aarch64__)
    uint32_t code = 0x14000000u | offset / 4;
    memcpy(w, &code, sizeof(code));
#else
    offset -= 5;
    w[0] = 0xe9;
    memcpy(w + 1, &offset, sizeof(offset));
#endif
}

/* What a compiler does for one slot of the executable mapping. On AMD64 that
 * is nothing, so there the translator hears of no publication. */
static void publish(unsigned char *x)
{
    __builtin___clear_cache((char *)x, (char *)x + STRIDE);
}

/* Another thread or process published; make this one fetch again. */
static void synchronize(void)
{
#if defined(__aarch64__)
    __asm__ volatile("isb" ::: "memory");
#endif
}

static uint32_t invoke(const unsigned char *x)
{
    uint32_t (*volatile function)(void) = (uint32_t (*)(void))(uintptr_t)x;
    return function();
}

static uint32_t update_value(uint32_t i)
{
    return i * 7 + 1;
}

/* Publishes to each slot in turn, many times over. */
static int updates(const char *name, unsigned char *w, unsigned char *x,
                   void (*write_code)(unsigned char *, uint32_t))
{
    int stale = 0;
    for (uint32_t i = 0; i < UPDATES; i++) {
        size_t slot = i % SLOTS * STRIDE;
        write_code(w + slot, update_value(i));
        publish(x + slot);
        stale += invoke(x + slot) != update_value(i);
    }
    if (stale)
        fprintf(stderr, "%s: %d stale answers\n", name, stale);
    return !stale;
}

static unsigned char *map(int protection, int flags, int fd)
{
    void *p = mmap(NULL, PAGE, protection, flags, fd, 0);
    require(p != MAP_FAILED);
    return p;
}

/* The writable and executable views of one page of a new file, with a first
 * function that has run. */
struct alias {
    int fd;
    unsigned char *w, *x;
};

static struct alias open_alias(uint32_t value)
{
    struct alias a = {.fd = memfd_create("alias", MFD_CLOEXEC)};
    require(a.fd >= 0 && !ftruncate(a.fd, PAGE));
    a.w = map(RW, MAP_SHARED, a.fd);
    a.x = map(RX, MAP_SHARED, a.fd);
    emit(a.w, value);
    publish(a.x);
    require(invoke(a.x) == value && invoke(a.x) == value);
    return a;
}

static void close_alias(struct alias a)
{
    require(!munmap(a.w, PAGE) && !munmap(a.x, PAGE) && !close(a.fd));
}

/* The code is compiled and run while its file has no writable mapping, and
 * the later one outlives the descriptor it came from. */
static void late_alias(void)
{
    struct alias a = open_alias(PRIMED);
    require(!munmap(a.w, PAGE));
    int kept = invoke(a.x) == PRIMED && invoke(a.x) == PRIMED;
    a.w = map(RW, MAP_SHARED, a.fd);
    require(!close(a.fd));
    check("updates through an alias mapped after the code ran",
          updates("late alias", a.w, a.x, emit) && kept);
    require(!munmap(a.w, PAGE) && !munmap(a.x, PAGE));
}

/* One warm executable page replaces another at its address. */
static void moved_page(void)
{
    struct alias a = open_alias(PRIMED), b = open_alias(OTHER);
    require(mremap(b.x, PAGE, PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, a.x) == a.x);
    check("a page moved over one that ran answers for itself", invoke(a.x) == OTHER);
    check("updates to the moved page", updates("moved page", b.w, a.x, emit));
    require(!munmap(b.w, PAGE) && !close(b.fd));
    close_alias(a);
}

/* A private copy and a shared page of one file, side by side, are made
 * executable by one call. */
static void private_neighbour(void)
{
    struct alias a = open_alias(PRIMED);
    unsigned char *area = mmap(NULL, 2 * PAGE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(area != MAP_FAILED);
    unsigned char *shared = area + PAGE;
    require(mmap(area, PAGE, RW, MAP_PRIVATE | MAP_FIXED, a.fd, 0) == area &&
            mmap(shared, PAGE, PROT_READ, MAP_SHARED | MAP_FIXED, a.fd, 0) == shared);
    emit(area, OTHER);
    require(!mprotect(area, 2 * PAGE, RX));
    publish(area);
    int apart = invoke(area) == OTHER && invoke(shared) == PRIMED;
    check("updates to a shared page beside a private copy",
          updates("private neighbour", a.w, shared, emit));
    check("a private copy and its file stay apart", apart && invoke(area) == OTHER);
    require(!munmap(area, 2 * PAGE));
    close_alias(a);
}

/* After the first pass no instruction changes, so nothing is recompiled: the
 * load itself must read the application's word. */
static void literals(void)
{
    struct alias a = open_alias(PRIMED);
    check("updates to a literal beside the code",
          updates("literals", a.w, a.x, emit_literal));
    close_alias(a);
}

static void post(int fd)
{
    require(write(fd, "", 1) == 1);
}

static void await(int fd)
{
    char byte;
    require(read(fd, &byte, 1) == 1);
}

/* Another process writes the function and points the branch in slot 0 at it,
 * so nothing but the bytes tells this one. The branch words recur, and a
 * translation of an earlier one may be used again only while it matches. */
static void other_process(void)
{
    struct alias a = open_alias(PRIMED);
    int published[2], called[2], status = -1, stale = 0;
    require(!pipe2(published, O_CLOEXEC) && !pipe2(called, O_CLOEXEC));
    pid_t pid = fork();
    require(pid >= 0);
    /* Each side keeps its own ends, so neither outwaits the other's death. */
    require(!close(published[!!pid]) && !close(called[!pid]));
    for (uint32_t i = 0; i < UPDATES; i++) {
        size_t slot = (1 + i % (SLOTS - 1)) * STRIDE;
        if (!pid) {
            emit(a.w + slot, update_value(i));
            publish(a.x + slot);
            emit_branch(a.w, (uint32_t)slot);
            publish(a.x);
            post(published[1]);
            await(called[0]);
        } else {
            await(published[0]);
            synchronize();
            stale += invoke(a.x) != update_value(i);
            stale += invoke(a.x) != update_value(i);
            post(called[1]);
        }
    }
    if (!pid)
        _exit(0);
    require(waitpid(pid, &status, 0) == pid && !status);
    if (stale)
        fprintf(stderr, "other process: %d stale answers\n", stale);
    check("another process rewrites a function and the branch to it", !stale);
    require(!close(published[0]) && !close(called[1]));
    close_alias(a);
}

/* Every page has different code, usually at the last one's address. */
static void lifetimes(void)
{
    enum { PAGES = 256 };
    int good = 0;
    for (uint32_t i = 0; i < PAGES; i++) {
        unsigned char *p = map(RW | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1);
        emit(p, i);
        publish(p);
        good += invoke(p) == i;
        require(!munmap(p, PAGE));
    }
    check("code in pages that are mapped and unmapped", good == PAGES);
}

/* One page both written and run, whose first function its creator has run. */
static unsigned char *jit;

static int child_rewrites(void)
{
    if (invoke(jit) != PRIMED)
        return 1;
    emit(jit, OTHER);
    publish(jit);
    return invoke(jit) == OTHER ? 0 : 2;
}

static void forked_copy(void)
{
    int status = in_child(child_rewrites);
    check("a fork child rewrites only its own copy", !status && invoke(jit) == PRIMED);
}

/* ---- Publication under running threads. */
enum { EXECUTORS = 2, VERSIONS = 64, CALLS_PER_YIELD = 1024 };
/* The last version the writer began and the last it finished. */
static volatile uint32_t begun, finished, stop;
static volatile uint32_t calls[EXECUTORS];
static uint32_t wrong, overlapped;

/* Changes the value the function returns with one store. */
static void patch(unsigned char *w, uint32_t value)
{
#if defined(__aarch64__)
    __atomic_store_n((uint32_t *)(void *)w, 0x52800000u | value << 5, __ATOMIC_RELEASE);
#else
    memcpy(w + 1, &value, sizeof(value));
#endif
}

static void *executor(void *argument)
{
    volatile uint32_t *called = argument;
    uint32_t last, count = 0;
    do {
        /* Once the writer has stopped, this makes one more call. */
        last = __atomic_load_n(&stop, __ATOMIC_ACQUIRE);
        uint32_t oldest = __atomic_load_n(&finished, __ATOMIC_ACQUIRE);
        synchronize();
        uint32_t got = invoke(jit);
        uint32_t newest = __atomic_load_n(&begun, __ATOMIC_ACQUIRE);
        if (oldest != newest)
            __atomic_add_fetch(&overlapped, 1, __ATOMIC_RELAXED);
        if ((got < oldest || got > newest) &&
            !__atomic_fetch_add(&wrong, 1, __ATOMIC_RELAXED))
            fprintf(stderr, "answered %u, not %u to %u\n", got, oldest, newest);
        __atomic_store_n(called, ++count, __ATOMIC_RELEASE);
        if (count % CALLS_PER_YIELD == 0)
            sched_yield();
    } while (!last);
    return NULL;
}

static void running_threads(void)
{
    pthread_t threads[EXECUTORS];
    emit(jit, 0);
    publish(jit);
    for (int i = 0; i < EXECUTORS; i++)
        require(!pthread_create(&threads[i], NULL, executor, (void *)&calls[i]));
    for (uint32_t version = 1; version <= VERSIONS; version++) {
        __atomic_store_n(&begun, version, __ATOMIC_RELEASE);
        patch(jit, version);
        publish(jit);
        __atomic_store_n(&finished, version, __ATOMIC_RELEASE);
        /* Let each finish a call, but do not wait for it to stop calling. */
        for (int i = 0; i < EXECUTORS; i++) {
            uint32_t seen = __atomic_load_n(&calls[i], __ATOMIC_ACQUIRE);
            while (__atomic_load_n(&calls[i], __ATOMIC_ACQUIRE) == seen)
                sched_yield();
        }
    }
    __atomic_store_n(&stop, 1, __ATOMIC_RELEASE);
    for (int i = 0; i < EXECUTORS; i++)
        require(!pthread_join(threads[i], NULL));
    fprintf(stderr, "publish: %u of %u calls overlapped a version\n", overlapped,
            calls[0] + calls[1]);
    check("no call answers with a version older than the last published", !wrong);
    /* A charge on every block can stop the writer inside a publication. */
    check("calls overlap a publication at period one", period() != 1 || overlapped);
}

int main(void)
{
    require(sysconf(_SC_PAGESIZE) == PAGE);
    sb_begin();
    late_alias();
    moved_page();
    private_neighbour();
    literals();
    other_process();
    lifetimes();
    jit = map(RW | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1);
    emit(jit, PRIMED);
    publish(jit);
    require(invoke(jit) == PRIMED);
    forked_copy();
    running_threads();
    return sb_end();
}
