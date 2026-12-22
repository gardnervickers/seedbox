/* Check the architectural values a signal or an application sees on either
 * side of a rewritten x86-64 instruction. Run unchanged under native Linux. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <ucontext.h>
#include <unistd.h>

#define PAGE 4096
#define CHECK(test) do { if (!(test)) { \
    fprintf(stderr, "instruction check at line %d failed\n", __LINE__); \
    _exit(1); \
} } while (0)

extern long calls(void);
extern long identifier(void);
extern long divide(void);
extern void copy(unsigned char *, unsigned char *, size_t, int);
extern char divide_ip[], divide_end[], copy_ip[];

/* The indirect call reads the old stack pointer. Its callee consumes that
 * argument with RET imm16. Both return addresses must be application PCs. */
__asm__(".text\n"
        "calls:\n"
        "mov %rsp,%r8\n"
        "lea callee(%rip),%r9\n"
        "push %r9\n"
        "stc\n"
        "call *(%rsp)\n"
        "after_call: jnc fail\n"
        "lea after_call(%rip),%rdx\n"
        "cmp %rdx,%rax\n"
        "jne fail\n"
        "cmp %rsp,%r8\n"
        "jne fail\n"
        "call direct\n"
        "after_direct: lea after_direct(%rip),%rdx\n"
        "cmp %rdx,%rax\n"
        "jne fail\n"
        "movq $71,-128(%rsp)\n"
        "mov $301,%ecx\n"
        "std\n"
        "stc\n"
        "1: jnc fail\n"
        "loop 1b\n"
        "pushfq\n"
        "pop %rdx\n"
        "cld\n"
        "and $0x401,%edx\n"
        "cmp $0x401,%edx\n"
        "jne fail\n"
        "mov -128(%rsp),%rax\n"
        "ret\n"
        "callee: mov (%rsp),%rax\n"
        "ret $8\n"
        "direct: mov (%rsp),%rax\n"
        "ret\n"
        "fail: cld\n"
        "xor %eax,%eax\n"
        "ret\n"

        "identifier: mov $39,%eax\n" /* getpid */
        "stc\n"
        "syscall\n"
        "successor: jnc fail\n"
        "lea successor(%rip),%rdx\n"
        "cmp %rdx,%rcx\n"
        "jne fail\n"
        "test $1,%r11d\n"
        "jz fail\n"
        "ret\n"

        "divide: mov $551,%esi\n"
        "mov $552,%edi\n"
        "mov $553,%eax\n"
        "movq %rax,%xmm7\n"
        "fld1\n"
        "xor %edx,%edx\n"
        "divide_ip: divq zero(%rip)\n"
        "divide_end: movq %xmm7,%rdx\n"
        "cmp %rax,%rdx\n"
        "jne fail\n"
        "fistpl -8(%rsp)\n"
        "add -8(%rsp),%eax\n"
        "ret\n"
        "zero: .quad 0\n"

        "copy: test %ecx,%ecx\n"
        "jz 2f\n"
        "std\n"
        "2: mov %rdx,%rcx\n"
        "copy_ip: rep movsb\n"
        "cld\n"
        "ret\n");

static volatile sig_atomic_t faults;
static unsigned char *volatile guard;
static unsigned char *volatile expected;
static volatile int backwards;
static unsigned char source[700];

/* Instructions this guest cannot run: a feature its CPUID does not
 * advertise, or a transition its kernel has no gate for. Each must fault
 * where it stands, with the original instruction's address in the frame,
 * instead of ending the thread group. */
static volatile sig_atomic_t probe_signal, probe_code;
static char *volatile probe_ip;
static char *volatile probe_resume;

#define REFUSED(name, bytes)                                                                 \
    static void name(void)                                                                   \
    {                                                                                        \
        __asm__ volatile("lea 1f(%%rip),%%rax\n\t"                                           \
                         "mov %%rax,%0\n\t"                                                  \
                         "lea 2f(%%rip),%%rax\n\t"                                           \
                         "mov %%rax,%1\n\t"                                                  \
                         "1: " bytes "\n\t"                                                  \
                         "2:"                                                                \
                         : "=m"(probe_ip), "=m"(probe_resume)                                \
                         :                                                                   \
                         : "rax", "memory");                                                 \
    }
REFUSED(xop, ".byte 0x8f, 0xe9, 0x78, 0xc1, 0xc0") /* VPHADDBW %xmm0,%xmm0 */
REFUSED(xabort, ".byte 0xc6, 0xf8, 0x00")
REFUSED(xbegin, ".byte 0xc7, 0xf8, 0x00, 0x00, 0x00, 0x00")
REFUSED(xend, ".byte 0x0f, 0x01, 0xd5")
REFUSED(xtest, ".byte 0x0f, 0x01, 0xd6")
/* FMA4 is VEX-encoded, so the decoder copies it and the processor decides.
 * Guest CPUID hides the feature, which stops a program selecting it. */
REFUSED(fma4, ".byte 0xc4, 0xe3, 0x79, 0x68, 0xc0, 0x00")
REFUSED(int80, "int $0x80")
REFUSED(sysenter, "sysenter")
REFUSED(sysexit, "sysexit")
REFUSED(sysret, "sysret")

static void handler(int sig, siginfo_t *info, void *opaque)
{
    greg_t *g = ((ucontext_t *)opaque)->uc_mcontext.gregs;
    if (probe_ip) {
        if (g[REG_RIP] != (greg_t)probe_ip)
            _exit(13);
        probe_signal = sig;
        probe_code = info->si_code;
        g[REG_RIP] = (greg_t)probe_resume;
        return;
    }
    if (sig == SIGFPE) {
        if (info->si_code != FPE_INTDIV || info->si_addr != divide_ip ||
            g[REG_RIP] != (greg_t)divide_ip || g[REG_RSI] != 551 ||
            g[REG_RDI] != 552 || g[REG_RAX] != 553)
            _exit(10);
        g[REG_RIP] = (greg_t)divide_end;
    } else {
        if (info->si_code != SEGV_ACCERR || info->si_addr != expected ||
            g[REG_RIP] != (greg_t)copy_ip || g[REG_RDI] != (greg_t)expected ||
            g[REG_RSI] != (greg_t)&source[backwards ? 399 : 300] ||
            g[REG_RCX] != 400 || !!(g[REG_EFL] & 0x400) != backwards)
            _exit(11);
        if (mprotect(guard, PAGE, PROT_READ | PROT_WRITE))
            _exit(12);
    }
    ++faults;
}

static void strings(void)
{
    unsigned char *p = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED);
    for (size_t i = 0; i < sizeof(source); ++i)
        source[i] = (i % 241) + 1;

    /* Fault after a whole 256-element piece and 44 elements of the next
     * one. Linux must see all 400 remaining iterations, including the tail. */
    for (int reverse = 0; reverse <= 1; ++reverse) {
        unsigned char *start = p + PAGE - (reverse ? 400 : 300);
        memset(start, 0, sizeof(source));
        backwards = reverse;
        guard = p + (reverse ? 0 : PAGE);
        expected = p + PAGE - reverse;
        CHECK(!mprotect(guard, PAGE, PROT_NONE));
        size_t i = reverse ? sizeof(source) - 1 : 0;
        int before = faults;
        copy(start + i, source + i, sizeof(source), reverse);
        CHECK(faults == before + 1 && !memcmp(start, source, sizeof(source)));
    }
    CHECK(!munmap(p, 2 * PAGE));

    /* A stop condition on the last element of a piece must not start a
     * further piece, even though its local RCX also reached zero. */
    for (size_t i = 254; i <= 256; ++i) {
        unsigned char same[sizeof(source)];
        memcpy(same, source, sizeof(source));
        same[i] = 0;
        size_t n = sizeof(source);
        unsigned char *a = same, *b = source;
        unsigned char eq;
        __asm__ volatile("repe cmpsb\nsete %0" : "=qm"(eq), "+D"(a), "+S"(b), "+c"(n)
                         : : "cc", "memory");
        CHECK(!eq && n == sizeof(source) - i - 1 && a == same + i + 1 && b == source + i + 1);
        a = same;
        n = sizeof(source);
        __asm__ volatile("repne scasb\nsete %0" : "=qm"(eq), "+D"(a), "+c"(n)
                         : "a"(0) : "cc", "memory");
        CHECK(eq && n == sizeof(source) - i - 1 && a == same + i + 1);
    }
}

static unsigned leaf(unsigned function, unsigned index, int want_ebx)
{
    unsigned eax, ebx, ecx, edx;
    __asm__ volatile("cpuid"
                     : "=a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx)
                     : "a"(function), "c"(index));
    (void)eax;
    (void)edx;
    return want_ebx ? ebx : ecx;
}

/* XOP, LWP, FMA4 and TBM in extended feature ECX, and RTM in leaf 7 EBX. */
#define ABSENT_ECX ((1u << 11) | (1u << 15) | (1u << 16) | (1u << 21))
#define ABSENT_EBX (1u << 11)

static void refused(uint32_t period)
{
    static const struct {
        const char *name;
        void (*run)(void);
    } absent[] = {{"xop", xop},
                  {"xabort", xabort},
                  {"xbegin", xbegin},
                  {"xend", xend},
                  {"xtest", xtest}},
      copied[] = {{"int80", int80},
                  {"sysenter", sysenter},
                  {"sysexit", sysexit},
                  {"sysret", sysret}};

    /* Hiding a feature in CPUID does not disable it in hardware, so the
     * guest must be told it has none of these before the translator starts
     * answering their encodings with #UD. */
    unsigned ecx = leaf(0x80000001, 0, 0), ebx = leaf(7, 0, 1);
    printf("DYNAMIC ABSENT %x %x\n", ecx & ABSENT_ECX, ebx & ABSENT_EBX);
    /* Only a translated run owns these encodings. Without translation they
     * are whatever this processor does with them, which no guest CPUID
     * changes: a processor with neither XOP nor RTM refuses all five, while
     * one that still enumerates RTM in its own CPUID executes XABORT and
     * XTEST, takes XBEGIN's fallback path, and raises #GP (SIGSEGV) on an
     * XEND with no transaction to end. Probing them untranslated would
     * assert that processor's choices, and would start a real hardware
     * transaction whose abort rolls back the probe's own bookkeeping. */
    for (unsigned i = 0; period && i < sizeof(absent) / sizeof(absent[0]); ++i) {
        probe_signal = 0;
        probe_code = 0;
        absent[i].run();
        probe_ip = NULL;
        /* The feature is absent under translation, so the encoding takes
         * #UD at the original instruction. Name it: nothing else does. */
        if (probe_signal != SIGILL || probe_code != ILL_ILLOPN)
            fprintf(stderr, "refused %s raised signal %d code %d\n", absent[i].name,
                    (int)probe_signal, (int)probe_code);
        CHECK(probe_signal == SIGILL && probe_code == ILL_ILLOPN);
    }
    /* These fault natively too: no gate for vector 0x80, an invalid
     * SYSENTER_CS and a ring-0 pair. Report the signal and code rather than
     * assuming them: the untranslated run is the oracle, and SYSENTER is
     * #UD rather than #GP in long mode on an AMD processor. */
    for (unsigned i = 0; i < sizeof(copied) / sizeof(copied[0]); ++i) {
        probe_signal = 0;
        probe_code = 0;
        copied[i].run();
        probe_ip = NULL;
        printf("DYNAMIC COPIED %s %d %d\n", copied[i].name, (int)probe_signal,
               (int)probe_code);
    }
    /* VEX-encoded FMA4 is copied, so both runs see whatever this processor
     * does with it. Nothing is assumed; the untranslated run is the oracle. */
    probe_signal = 0;
    probe_code = 0;
    fma4();
    probe_ip = NULL;
    printf("DYNAMIC VEX fma4 %d %d\n", (int)probe_signal, (int)probe_code);
}

int main(void)
{
    uint32_t settings[2] = {0};
    int fd = open("/settings", O_RDONLY | O_CLOEXEC);
    CHECK(fd >= 0 && read(fd, settings, sizeof(settings)) == sizeof(settings) && !close(fd));
    struct sigaction action = {.sa_sigaction = handler, .sa_flags = SA_SIGINFO};
    sigemptyset(&action.sa_mask);
    CHECK(!sigaction(SIGSEGV, &action, NULL) && !sigaction(SIGFPE, &action, NULL) &&
          !sigaction(SIGILL, &action, NULL));
    CHECK(calls() == 71 && identifier() == getpid());
    CHECK(divide() == 554 && faults == 1);
    strings();
    /* ECX is zero. Compare the complete register with an untranslated
     * execution on the same CPU, including any retained upper bits. */
    uint64_t count = 0x1234567800000000, src = 0, dst = 0;
    __asm__ volatile("addr32 rep movsb" : "+c"(count), "+S"(src), "+D"(dst) : : "memory");
    printf("DYNAMIC INSTRUCTIONS %016lx\n", count);
    refused(settings[0]);
    return 0;
}
