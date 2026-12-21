/* Publication and precise x86 instruction-fetch exceptions. The same
 * assertions run under ordinary Linux execution and the opt-in compiler. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <ucontext.h>
#include <unistd.h>

#define PAGE 4096
#define CHECK(test) do { if (!(test)) { \
    fprintf(stderr, "memory check at line %d, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

typedef int (*code)(void);
static unsigned char alt[65536];
static volatile sig_atomic_t expected_signal, expected_code, expected_error, hits;
static volatile uintptr_t original_pc, fault_address;
extern int handled(void);

__asm__(".text\nhandled: mov $111,%eax\nret\n");

static void fault(int sig, siginfo_t *info, void *opaque)
{
    ucontext_t *ctx = opaque;
    greg_t *g = ctx->uc_mcontext.gregs;
    uintptr_t sp = (uintptr_t)&ctx;
    if (sp < (uintptr_t)alt || sp >= (uintptr_t)alt + sizeof(alt))
        _exit(50);
    if (sig != expected_signal || info->si_code != expected_code)
        _exit(51);
    if ((uintptr_t)g[REG_RIP] != original_pc || (uintptr_t)info->si_addr != fault_address)
        _exit(52);
    if ((sig == SIGBUS || sig == SIGSEGV) &&
        ((uintptr_t)g[REG_CR2] != fault_address || g[REG_TRAPNO] != 14 ||
         g[REG_ERR] != expected_error))
        _exit(53);
    g[REG_RIP] = (greg_t)handled;
    ++hits;
}

enum { FETCH = 0x14, FETCH_PRESENT = 0x15 }; /* user-mode instruction fetch, P bit */

static void expect(unsigned char *entry, int sig, int why, const void *address, int error)
{
    int before = hits;
    expected_signal = sig;
    expected_code = why;
    expected_error = error;
    fault_address = (uintptr_t)address;
    original_pc = (uintptr_t)entry + (sig == SIGTRAP);
    CHECK(((code)entry)() == 111 && hits == before + 1);
}

static void publish(unsigned char *p, uint32_t value)
{
    p[0] = 0xb8;
    memcpy(p + 1, &value, sizeof(value));
    p[5] = 0xc3;
}

struct channel {
    code read;
    int notify[2], resume[2];
};

static void *reader(void *opaque)
{
    struct channel *c = opaque;
    char msg = 'R';
    CHECK(c->read() == 5 && c->read() == 5);
    CHECK(write(c->notify[1], &msg, 1) == 1);
    CHECK(read(c->resume[0], &msg, 1) == 1 && msg == 'W');
    CHECK(c->read() == 7);
    return NULL;
}

static void aliases(void)
{
    int fd = memfd_create("code", MFD_CLOEXEC);
    CHECK(fd >= 0 && !ftruncate(fd, 2 * PAGE));
    unsigned char *rw = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    unsigned char *rx = mmap(NULL, 2 * PAGE, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
    CHECK(rw != MAP_FAILED && rx != MAP_FAILED);
    unsigned char *entry = rx + PAGE - 2;
    publish(rw + PAGE - 2, 3);
    CHECK(((code)entry)() == 3);
    publish(rw + PAGE - 2, 5);
    CHECK(((code)entry)() == 5);

    struct channel ch = {.read = (code)entry};
    pthread_t thread;
    char msg;
    CHECK(!pipe(ch.notify) && !pipe(ch.resume));
    CHECK(!pthread_create(&thread, NULL, reader, &ch));
    CHECK(read(ch.notify[0], &msg, 1) == 1 && msg == 'R');
    publish(rw + PAGE - 2, 7);
    CHECK(write(ch.resume[1], "W", 1) == 1);
    CHECK(!pthread_join(thread, NULL));
    CHECK(!close(ch.notify[0]) && !close(ch.notify[1]));
    CHECK(!close(ch.resume[0]) && !close(ch.resume[1]));
    CHECK(((code)entry)() == 7);

    CHECK(!mprotect(rx + PAGE, PAGE, PROT_READ));
    expect(entry, SIGSEGV, SEGV_ACCERR, rx + PAGE, FETCH_PRESENT);
    CHECK(!mprotect(rx + PAGE, PAGE, PROT_EXEC));
    CHECK(((code)entry)() == 7);
    CHECK(!ftruncate(fd, PAGE));
    expect(entry, SIGBUS, BUS_ADRERR, rx + PAGE, FETCH);
    CHECK(!mprotect(rx + PAGE, PAGE, PROT_READ));
    expect(entry, SIGBUS, BUS_ADRERR, rx + PAGE, FETCH);
    CHECK(!munmap(rx, 2 * PAGE) && !munmap(rw, 2 * PAGE) && !close(fd));
}

int main(void)
{
    stack_t stack = {.ss_sp = alt, .ss_size = sizeof(alt)};
    struct sigaction action = {.sa_sigaction = fault, .sa_flags = SA_SIGINFO | SA_ONSTACK};
    CHECK(!sigaltstack(&stack, NULL));
    sigemptyset(&action.sa_mask);
    CHECK(!sigaction(SIGSEGV, &action, NULL) && !sigaction(SIGBUS, &action, NULL));
    CHECK(!sigaction(SIGTRAP, &action, NULL) && !sigaction(SIGILL, &action, NULL));
    int rwx = PROT_READ | PROT_WRITE | PROT_EXEC;
    int flags = MAP_PRIVATE | MAP_ANONYMOUS;
    unsigned char *p = mmap(NULL, 2 * PAGE, rwx, flags, -1, 0);
    CHECK(p != MAP_FAILED);
    publish(p, 37);
    CHECK(((code)p)() == 37);
    publish(p, 42);
    CHECK(((code)p)() == 42);
    CHECK(!mprotect(p, PAGE, PROT_READ));
    expect(p, SIGSEGV, SEGV_ACCERR, p, FETCH_PRESENT);
    CHECK(!mprotect(p, PAGE, PROT_NONE));
    expect(p, SIGSEGV, SEGV_ACCERR, p, FETCH);
    CHECK(!mprotect(p, PAGE, PROT_EXEC));
    CHECK(((code)p)() == 42);
    CHECK(mmap(p, PAGE, PROT_WRITE | PROT_READ, flags | MAP_FIXED, -1, 0) == p);
    /* Linux faults in an accessible page before reporting an NX fault. */
    expect(p, SIGSEGV, SEGV_ACCERR, p, FETCH_PRESENT);
    publish(p, 42);
    expect(p, SIGSEGV, SEGV_ACCERR, p, FETCH_PRESENT);
    CHECK(!mprotect(p, PAGE, rwx));

    /* Publish an edit to a later instruction in this same basic block.
     * CPUID serializes execution without introducing a branch. */
    static const unsigned char patch[] = {
        0xc6, 0x05, 7, 0, 0, 0, 83, /* movb $83,7(%rip) */
        0x53, 0x31, 0xc0, 0x0f, 0xa2, 0x5b, /* push rbx; xor eax,eax; cpuid; pop rbx */
        0xb8, 42, 0, 0, 0, 0xc3, /* mov $42,eax; ret */
    };
    memcpy(p, patch, sizeof(patch));
    CHECK(((code)p)() == 83);
    memcpy(p, patch, sizeof(patch));
    CHECK(((code)p)() == 83);

    p[0] = 0xcc;
    expect(p, SIGTRAP, SI_KERNEL, NULL, 0);
    p[0] = 0x0f;
    p[1] = 0x0b;
    expect(p, SIGILL, ILL_ILLOPN, p, 0);
    CHECK(!munmap(p + PAGE, PAGE));
    publish(p + PAGE - 6, 91);
    CHECK(((code)(p + PAGE - 6))() == 91);
    p[PAGE - 1] = 0x0f;
    expect(p + PAGE - 1, SIGSEGV, SEGV_MAPERR, p + PAGE, FETCH);
    CHECK(!munmap(p, PAGE));
    aliases();
    puts("DYNAMIC MEMORY");
    return 0;
}
