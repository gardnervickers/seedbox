/* Linux AArch64. The handler verifies the logical PC and siginfo, then
 * returns to the caller, retries the same instruction after repair, or
 * steps over it. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/magic.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/vfs.h>
#include <sys/wait.h>
#include <time.h>
#include <ucontext.h>
#include <unistd.h>
#include "dynamic.h"

#define PAGE 4096
#define RX (PROT_READ | PROT_EXEC)
#define RW (PROT_READ | PROT_WRITE)
#define check(test) do { if (!(test)) { \
    fprintf(stderr, "mapping check at line %d failed, errno=%d\n", __LINE__, errno); \
    exit(1); \
} } while (0)

enum { MISSES = 1, RESETS = 3, CHARGES = 4, DEBITS = 14, UNDEFINED = 15 };
static uint32_t period;
static volatile sig_atomic_t expected, code, observed, repair, step_over;
static uintptr_t volatile address;

/* Both the normal return and an edited signal frame must expose the
 * original BL successor, even after the leaf's direct link is warm. */
__asm__(".pushsection .text.links,\"ax\"\n"
        ".global tiny_call, tiny_next, tiny_load\n"
        ".balign 4\n"
        "tiny_call: mov x9, x30\n"
        "mov x17, #23\n"
        "cmp x17, #23\n"
        "bl tiny_load\n"
        "tiny_next: adr x10, tiny_next\n"
        "ccmp x30, x10, #0, eq\n"
        "ccmp x17, #23, #0, eq\n"
        "csel w0, w0, wzr, eq\n"
        "mov x30, x9\n"
        "ret\n"
        "tiny_load: ldr w0, [x0]\n"
        "ret\n"
        ".popsection\n");
extern int tiny_call(const int *);
extern uint32_t tiny_load[], tiny_next[];
static const int value = 144;

static volatile uint8_t flag_byte;
static const uint64_t x16_val1 = 0x5555;
static const uint64_t x16_val2 = 0x2222;

__asm__(".pushsection .text.hardening,\"ax\"\n"
        ".global x16_run_fault, x16_fault_first, x16_fault_mid\n"
        ".global x18_run_add, adrp_ldrb_cbz_x16, fused_llsc_inc\n"
        ".balign 4\n"
        /* The branch ends the logical block, so the faulting load is the
         * first step of the coalesced X16 run: X16 holds the application's
         * own value, not a committed one, when it faults there. */
        "x16_run_fault:\n"
        "mov x16, #0x1234\n"
        "b x16_run_body\n"
        ".balign 4\n"
        "x16_run_body:\n"
        "x16_fault_first: ldr x16, [x0]\n"
        "x16_fault_mid: ldr x1, [x1]\n"
        "add x0, x16, x1\n"
        "ret\n"
        ".balign 4\n"
        "x18_run_add:\n"
        "mov x9, x18\n"
        "mov x18, x0\n"
        "add x18, x18, #3\n"
        "add x0, x0, #1\n"
        "add x18, x18, #5\n"
        "add x0, x0, x18\n"
        "mov x18, x9\n"
        "ret\n"
        ".balign 4\n"
        "adrp_ldrb_cbz_x16:\n"
        "adrp x16, flag_byte\n"
        "ldrb w16, [x16, :lo12:flag_byte]\n"
        "cbz w16, 1f\n"
        "add w0, w16, #10\n"
        "ret\n"
        "1: mov w0, #99\n"
        "ret\n"
        ".balign 4\n"
        "fused_llsc_inc:\n"
        "1: ldaxr x1, [x0]\n"
        "add x2, x1, #1\n"
        "stlxr w3, x2, [x0]\n"
        "cbnz w3, 1b\n"
        "mov x0, x2\n"
        "ret\n"
        ".popsection\n");
extern uint64_t x16_run_fault(const uint64_t *, const uint64_t *);
extern uint32_t x16_fault_first[], x16_fault_mid[];
extern uint64_t x18_run_add(uint64_t);
extern uint32_t adrp_ldrb_cbz_x16(void);
extern uint64_t fused_llsc_inc(uint64_t *);

static void fault(int signal, siginfo_t *info, void *context)
{
    ucontext_t *uc = context;
    if (uc->uc_mcontext.pc == (uintptr_t)tiny_load) {
        if (signal != SIGSEGV || info->si_code != SEGV_MAPERR || info->si_addr ||
            uc->uc_mcontext.regs[30] != (uintptr_t)tiny_next || uc->uc_mcontext.regs[0])
            _exit(82);
        observed++;
        uc->uc_mcontext.regs[0] = (uintptr_t)&value;
        return;
    }
    if (uc->uc_mcontext.pc == (uintptr_t)x16_fault_first) {
        if (signal != SIGSEGV || uc->uc_mcontext.regs[16] != 0x1234)
            _exit(84);
        observed++;
        uc->uc_mcontext.regs[0] = (uintptr_t)&x16_val1;
        return;
    }
    if (uc->uc_mcontext.pc == (uintptr_t)x16_fault_mid) {
        if (signal != SIGSEGV || uc->uc_mcontext.regs[16] != 0x5555)
            _exit(85);
        observed++;
        uc->uc_mcontext.regs[1] = (uintptr_t)&x16_val2;
        return;
    }
    if (signal != expected || info->si_code != code ||
        (uintptr_t)info->si_addr != address || uc->uc_mcontext.pc != address)
        _exit(80);
    if ((signal == SIGSEGV || (signal == SIGBUS && code == BUS_ADRERR)) &&
        uc->uc_mcontext.fault_address != address)
        _exit(83);
    observed++;
    if (repair) {
        if (mprotect((void *)address, PAGE, RX)) _exit(81);
        repair = 0;
    } else if (step_over) {
        uc->uc_mcontext.pc = address + 4;
    } else {
        uc->uc_mcontext.pc = uc->uc_mcontext.regs[30];
        uc->uc_mcontext.regs[0] = 111;
    }
}

static void write_code(uint32_t *dst, unsigned value)
{
    dst[0] = 0x52800000u | (value << 5);
    dst[1] = 0xd65f03c0u;
    __builtin___clear_cache((char *)dst, (char *)(dst + 2));
}

static int call(void *p)
{
    int (*volatile function)(void) = p;
    return function();
}

static void expect_fault(void *p, int signal, int reason, int result)
{
    address = (uintptr_t)p;
    expected = signal;
    code = reason;
    observed = 0;
    check(call(p) == result);
    check(observed == 1);
    expected = 0;
}

/* Keep the whole page in the original executable, with no other code on
 * it. This enters through the normal program-text path before revocation. */
__asm__(".pushsection .text.probe,\"ax\"\n"
        ".balign 4096\n"
        "text_page: mov w0, #37\n"
        "ret\n"
        ".balign 4096\n"
        ".popsection\n");
extern uint32_t text_page[];

/* Revisit both directions of each conditional after the destination
 * has been published. Both arms need X17 and the flags set by CMP. */
__asm__(".pushsection .text.links,\"ax\"\n"
        ".balign 4\n"
        "linked_loop: mov w17, #200\n"
        "mov w0, wzr\n"
        "1: cmp w17, #1\n"
        "tbz w17, #0, 2f\n"
        "add w0, w0, #1\n"
        "b 3f\n"
        "2: add w0, w0, #2\n"
        "3: sub w17, w17, #1\n"
        "cbnz w17, 1b\n"
        "b.ne 4f\n"
        "ret\n"
        "4: mov w0, #-1\n"
        "ret\n"
        ".popsection\n");
extern int linked_loop(void);

static void clock_gates(void)
{
    struct timespec ts = { .tv_nsec = -1 };
    struct timeval tv = { .tv_usec = -1 };
    check(!syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &ts));
    check(ts.tv_nsec >= 0 && ts.tv_nsec < 1000000000);
    check(!syscall(SYS_gettimeofday, &tv, NULL));
    check(tv.tv_usec >= 0 && tv.tv_usec < 1000000);
    /* The fast vector must decline these and let Linux report the error. */
    check(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, NULL) == -1 && errno == EFAULT);
    check(syscall(SYS_clock_gettime, -1, &ts) == -1 && errno == EINVAL);
}

static uint64_t counter(unsigned index)
{
    uint64_t stats[SB_STATS_BYTES / 8];
    if (!period)
        return 0;
    check(!prctl(SB_STATS, stats, sizeof(stats), 0, 0));
    return stats[index];
}

/* Encodings the processor refuses outside UDF: an unallocated word, a
 * reserved field and an instruction that is UNDEFINED at EL0. A stale
 * function pointer, a JIT guard word or a feature probe reaches one of
 * these, so each must raise SIGILL at its own instruction and a handler
 * must be able to step over it and continue in the same block. */
static void undefined_words(uint32_t *page)
{
    static const uint32_t words[] = {
        0x00100000, /* reserved group outside UDF; an M1 runs 0x00200000 */
        0x02000000, /* unallocated top-level group */
        0xffffffff, /* unallocated Advanced SIMD row */
        0x3e000000, /* floating-point row with S set */
        0x55000010, /* conditional branch with o1 set */
        0x56000000, /* conditional branch with the high op1 bit set */
        0xd4000002, /* HVC at EL0 */
        0xd69f03e0, /* ERET at EL0 */
        0xd61f0001, /* BR with a nonzero op4 */
        0xb9c00000, /* LDR with a reserved size and opc */
        0x68400000, /* LDPSW with no non-temporal form */
        0x0c000c00, /* ST4 .1D with Q clear */
        0xdc000000, /* literal load with opc 11 for the vector bank */
        0x12400400, /* 32-bit logical immediate with N set */
        0x0bc00000, /* add/subtract shifted register with shift 11 */
        0x1ac01800, /* reserved data-processing (2 source) opcode */
    };
    uint64_t before = counter(UNDEFINED);
    for (unsigned i = 0; i < sizeof(words) / sizeof(words[0]); i++) {
        /* Name the word on the console so a failure below identifies it. */
        fprintf(stderr, "undefined %08x\n", words[i]);
        page[0] = words[i];
        page[1] = 0x52800b40; /* mov w0, #90 */
        page[2] = 0xd65f03c0; /* ret */
        __builtin___clear_cache((char *)page, (char *)(page + 3));
        expect_fault(page, SIGILL, ILL_ILLOPC, 111);
        step_over = 1;
        expect_fault(page, SIGILL, ILL_ILLOPC, 90);
        step_over = 0;
    }
    /* Each word is compiled at least once; the counter is a per-publication
     * total, so this is a lower bound, not a per-word count. Earlier UDF and
     * DCPS entries on this page are counted the same way. */
    if (period)
        check(counter(UNDEFINED) >= before + sizeof(words) / sizeof(words[0]));
}

/* A vDSO change revokes the child's proof. The parent still has its
 * own unmodified mappings for the program-text check below. */
static void change_vdso(void)
{
    pid_t pid = fork();
    check(pid >= 0);
    if (!pid) {
        void *vdso = (void *)getauxval(AT_SYSINFO_EHDR);
        struct timespec ts;
        check(vdso && !clock_gettime(CLOCK_MONOTONIC, &ts));
        uint64_t before = counter(RESETS);
        check(!mprotect(vdso, PAGE, PROT_READ));
        check(!mprotect(vdso, PAGE, RX));
        check(!clock_gettime(CLOCK_MONOTONIC, &ts));
        if (period)
            check(counter(RESETS) == before + 1);
        _exit(0);
    }
    int status;
    check(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && !WEXITSTATUS(status));
}

/* Warm every supported length at the end of a page. Change one word
 * at a time through the writable alias. The next page is inaccessible. */
static void page_tails(uint32_t *rw, uint32_t *rx)
{
    for (int n = 1; n <= SB_WORDS; n++) {
        uint32_t *p = rw + PAGE / 4 - n;
        uint32_t *entry = rx + PAGE / 4 - n;
        int (*volatile function)(int) = (void *)entry;

        for (int i = 0; i < n - 1; i++)
            p[i] = 0x11000400; /* add w0,w0,#1 */
        p[n - 1] = 0xd65f03c0; /* ret */
        __builtin___clear_cache((char *)p, (char *)(p + n));
        check(function(1) == n);
        check(function(1) == n);
        for (int i = 0; i < n - 1; i++) {
            p[i] = 0x11000800; /* add w0,w0,#2 */
            __builtin___clear_cache((char *)&p[i], (char *)&p[i + 1]);
            check(function(1) == n + 1);
            p[i] = 0x11000400;
            __builtin___clear_cache((char *)&p[i], (char *)&p[i + 1]);
            check(function(1) == n);
        }
        /* A stale trailing word would return instead of trapping. */
        p[n - 1] = 0xd4200000; /* brk #0 */
        __builtin___clear_cache((char *)&p[n - 1], (char *)(p + n));
        address = (uintptr_t)&entry[n - 1];
        expected = SIGTRAP;
        code = TRAP_BRKPT;
        observed = 0;
        check(function(1) == 111);
        check(observed == 1);
        expected = 0;
    }
}

static void replace_program_text(void)
{
    check(call(text_page) == 37);
    check(call(text_page) == 37);
    uint64_t before = counter(RESETS);
    check(!mprotect(text_page, PAGE, PROT_READ));
    expect_fault(text_page, SIGSEGV, SEGV_ACCERR, 111);
    check(!mprotect(text_page, PAGE, RW));
    write_code(text_page, 52);
    check(!mprotect(text_page, PAGE, RX));
    check(call(text_page) == 52);
    if (period)
        check(counter(RESETS) == before + 1);
}

static uint32_t *warm_file(const char *path)
{
    int fd = open(path, O_RDONLY);
    check(fd >= 0);
    uint32_t *p = mmap(NULL, PAGE, RX, MAP_PRIVATE, fd, 0);
    check(p != MAP_FAILED && !close(fd));
    check(call(p) == 37);
    check(call(p) == 37);
    return p;
}

/* At period one this measures every logical charge at the same call sites
 * before and after granting write access to the unchanged file. */
__attribute__((noinline))
static uint64_t charged_calls(uint32_t *p)
{
    uint64_t before = counter(CHARGES);
    for (int i = 0; i < 16; i++)
        check(call(p) == 37);
    uint64_t after = counter(CHARGES);
    check(after > before);
    return after - before;
}

/* Count the partial period as well as whole charges. Use the same call
 * sites for both paths and prime them before measuring cache misses. */
__attribute__((noinline))
static uint64_t truncated_call(uint32_t *entry, uint64_t *misses)
{
    uint64_t start = counter(MISSES);
    uint64_t before = counter(DEBITS);
    expect_fault(entry, SIGBUS, BUS_ADRERR, 111);
    uint64_t after = counter(DEBITS);
    *misses = counter(MISSES) - start;
    if (period)
        check(after > before);
    return after - before;
}

static void truncate_odd_blocks(int fd, uint32_t *rw, uint32_t *rx)
{
    /* Separate entries for the inline and shared source checks. Keep the
     * same mapping and PC for the cold and warm measurements of each. */
    for (int n = 3; n <= 35; n += 32) {
        uint32_t *p = rw + n;
        uint32_t *entry = rx + n;
        check(!ftruncate(fd, 0));
        uint64_t misses;
        truncated_call(entry, &misses);
        uint64_t cold = truncated_call(entry, &misses);
        if (period)
            check(misses == 1);
        check(!ftruncate(fd, PAGE));
        for (int i = 0; i < n - 2; i++)
            p[i] = 0xd503201f; /* nop */
        write_code(p + n - 2, 37);
        __builtin___clear_cache((char *)p, (char *)(p + n));
        check(call(entry) == 37 && call(entry) == 37);
        check(!ftruncate(fd, 0));
        check(truncated_call(entry, &misses) == cold);
        check(misses == 0);
        check(!ftruncate(fd, PAGE));
    }
}

static void change_library_text(int ramfs)
{
    uint32_t word = 0x52800000u | (52 << 5);
    uint32_t *p = warm_file("/library");

    /* Open the same inode twice. Dropping execute permission on q can
     * invalidate a fixed link only after we have called through q. */
    int fd = open("/library", O_RDONLY);
    check(fd >= 0);
    uint32_t *q = mmap(NULL, PAGE, RX, MAP_PRIVATE, fd, 0);
    check(q != MAP_FAILED && !close(fd));
    uint64_t before = counter(RESETS);
    check(!mprotect(q, PAGE, PROT_READ));
    check(counter(RESETS) == before);
    check(!mprotect(q, PAGE, RX));
    check(call(q) == 37);
    check(!mprotect(q, PAGE, PROT_READ));
    if (period)
        check(counter(RESETS) == before + ramfs);
    expect_fault(q, SIGSEGV, SEGV_ACCERR, 111);
    check(!munmap(q, PAGE));
    check(call(p) == 37);

    check(!link("/library", "/other"));
    before = counter(RESETS);
    pid_t child = fork();
    check(child >= 0);
    if (!child) {
        /* The parent neither changes its VMA nor opens a writer. */
        fd = open("/other", O_WRONLY);
        check(fd >= 0 && pwrite(fd, &word, 4, 0) == 4 && !close(fd));
        _exit(0);
    }
    int status;
    check(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
    if (period)
        check(counter(RESETS) == before + ramfs);
    __builtin___clear_cache((char *)p, (char *)(p + 1));
    check(call(p) == 52);

    p = warm_file("/truncated");
    before = counter(RESETS);
    fd = open("/truncated", O_RDONLY | O_TRUNC);
    check(fd >= 0 && !close(fd));
    if (period)
        check(counter(RESETS) == before + ramfs);
    expect_fault(p, SIGBUS, BUS_ADRERR, 111);

    /* A writable alias survives close. The private mapping still reads
     * file pages until the first copy on write. */
    p = warm_file("/shared");
    uint64_t charges = period == 1 ? charged_calls(p) : 0;
    fd = open("/shared", O_RDWR);
    check(fd >= 0);
    if (period == 1)
        check(charged_calls(p) == charges);
    uint32_t *alias = mmap(NULL, PAGE, RW, MAP_SHARED, fd, 0);
    check(alias != MAP_FAILED && !close(fd));
    p = warm_file("/shared");
    write_code(alias, 66);
    check(call(p) == 66);

    check(!mkdir("/proc", 0555) && !mount("proc", "/proc", "proc", 0, NULL));
    fd = open("/proc/self/mem", O_WRONLY);
    check(fd >= 0);
    p = warm_file("/private");
    check(!mprotect(p, PAGE, PROT_READ));
    expect_fault(p, SIGSEGV, SEGV_ACCERR, 111);
    check(!mprotect(p, PAGE, RX));
    check(call(p) == 37);
    check(pwrite(fd, &word, 4, (off_t)(uintptr_t)p) == 4 && !close(fd));
    __builtin___clear_cache((char *)p, (char *)(p + 1));
    check(call(p) == 52);
    check(!madvise(p, PAGE, MADV_DONTNEED));
    check(call(p) == 37);
    check(!mprotect(p, PAGE, PROT_READ));
    expect_fault(p, SIGSEGV, SEGV_ACCERR, 111);
}

static void exercise_hardening(void)
{
    /* Coalesced X16 run: normal path, fault before commit, fault after commit. */
    check(x16_run_fault(&x16_val1, &x16_val2) == 0x7777);
    observed = 0;
    check(x16_run_fault(NULL, &x16_val2) == 0x7777);
    check(observed == 1);
    observed = 0;
    check(x16_run_fault(&x16_val1, NULL) == 0x7777);
    check(observed == 1);
    observed = 0;
    check(x16_run_fault(NULL, NULL) == 0x7777);
    check(observed == 2);

    /* Coalesced X18 run, folded ADRP+LDRB+CBZ, and fused LDAXR+STLXR loop. */
    uint64_t counter = 0;
    for (uint64_t i = 0; i < 64; i++) {
        check(x18_run_add(i) == 2 * i + 9);
        flag_byte = (uint8_t)(i & 1 ? 7 : 0);
        check(adrp_ldrb_cbz_x16() == (i & 1 ? 17u : 99u));
        check(fused_llsc_inc(&counter) == i + 1);
    }
    check(counter == 64);

    /* Alternating multi-syscall continuations. */
    long pid = syscall(SYS_getpid);
    long ppid = syscall(SYS_getppid);
    long uid = syscall(SYS_getuid);
    for (int i = 0; i < 64; i++) {
        check(syscall(SYS_getpid) == pid);
        check(syscall(SYS_getppid) == ppid);
        check(syscall(SYS_getuid) == uid);
    }

    /* Invalid prctl checks. */
    uint64_t stats[SB_STATS_BYTES / 8];
    if (prctl(SB_STATS, stats, sizeof(stats), 0, 0) == 0) {
        check(prctl(SB_STATS, stats, 8, 0, 0) == -1 && errno == EINVAL);
        check(prctl(SB_STATS, (void *)1, sizeof(stats), 0, 0) == -1 && errno == EFAULT);
        check(prctl(SB_ARM_DYNAMIC, 1, (uintptr_t)stats, PAGE, 0) == -1 &&
              (errno == EBUSY || errno == EINVAL));
    }
}

static void check_sealed_vmas(void)
{
    uint64_t stats[SB_STATS_BYTES / 8];
    if (prctl(SB_STATS, stats, sizeof(stats), 0, 0) != 0)
        return;
    FILE *maps = fopen("/proc/self/maps", "r");
    check(maps != NULL);
    char line[512];
    int sealed_seen = 0;
    while (fgets(line, sizeof(line), maps)) {
        if (!strstr(line, "pv-cache") && !strstr(line, "pv-translator"))
            continue;
        unsigned long start = 0, end = 0;
        if (sscanf(line, "%lx-%lx", &start, &end) == 2 && end > start) {
            check(munmap((void *)start, PAGE) == -1);
            check(mprotect((void *)start, PAGE, RW | PROT_EXEC) == -1);
            check(mremap((void *)start, PAGE, PAGE * 2, 0) == MAP_FAILED);
            sealed_seen++;
        }
    }
    check(!fclose(maps));
    check(sealed_seen > 0);
}

int main(void)
{
    struct sigaction sa = {.sa_sigaction = fault, .sa_flags = SA_SIGINFO};
    sigemptyset(&sa.sa_mask);
    check(!sigaction(SIGSEGV, &sa, NULL));
    check(!sigaction(SIGBUS, &sa, NULL));
    check(!sigaction(SIGILL, &sa, NULL));
    check(!sigaction(SIGTRAP, &sa, NULL));

    exercise_hardening();
    check(linked_loop() == 300);
    for (int i = 0; i < 64; i++)
        check(tiny_call(&value) == value);
    observed = 0;
    check(tiny_call(NULL) == value);
    check(observed == 1);
    clock_gates();
    int settings = open("/settings", O_RDONLY);
    check(settings >= 0 && read(settings, &period, sizeof(period)) == sizeof(period));
    check(!close(settings));
    struct statfs fs;
    check(!statfs("/library", &fs));
    check(fs.f_type == RAMFS_MAGIC || fs.f_type == TMPFS_MAGIC);
    change_vdso();
    change_library_text(fs.f_type == RAMFS_MAGIC);
    check_sealed_vmas();
    replace_program_text();
    check(linked_loop() == 300);
    int fd = memfd_create("code", MFD_CLOEXEC);
    check(fd >= 0 && !ftruncate(fd, PAGE));
    uint32_t *rw = mmap(NULL, PAGE, RW, MAP_SHARED, fd, 0);
    void *rx = mmap(NULL, 2 * PAGE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(rw != MAP_FAILED && rx != MAP_FAILED);
    check(mmap(rx, PAGE, RX, MAP_SHARED | MAP_FIXED, fd, 0) == rx);
    if (period == 0 || period == 1 || period == 97)
        truncate_odd_blocks(fd, rw, rx);
    page_tails(rw, rx);
    for (unsigned i = 1; i <= 256; i++) {
        write_code(rw, i);
        check(call(rx) == (int)i);
    }
    /* A warm index must reject all three misaligned forms of the same
     * target, even at the last byte of a page. Check PC and si_addr. */
    for (unsigned byte = 1; byte <= 3; byte++)
        expect_fault((char *)rx + byte, SIGBUS, BUS_ADRALN, 111);
    expect_fault((char *)rx + PAGE - 1, SIGBUS, BUS_ADRALN, 111);
    check(call(rx) == 256);
    /* Keep exactly the same bytes across both permission changes. */
    check(!mprotect(rx, PAGE, PROT_EXEC));
    check(call(rx) == 256 && call(rx) == 256);
    check(!mprotect(rx, PAGE, RX));
    check(call(rx) == 256 && call(rx) == 256);
    check(!mprotect(rx, PAGE, PROT_EXEC));
    for (unsigned i = 1; i <= 32; i++) {
        write_code(rw, i);
        check(call(rx) == (int)i);
    }
    check(!mprotect(rx, PAGE, PROT_READ));
    expect_fault(rx, SIGSEGV, SEGV_ACCERR, 111);
    repair = 1;
    expect_fault(rx, SIGSEGV, SEGV_ACCERR, 32);
    check(!ftruncate(fd, 0));
    expect_fault(rx, SIGBUS, BUS_ADRERR, 111);
    check(!munmap(rw, PAGE) && !munmap(rx, 2 * PAGE) && !close(fd));

    uint32_t *p = mmap(NULL, 2 * PAGE, RW, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(p != MAP_FAILED);
    for (unsigned i = 1; i <= 64; i++) {
        check(!mprotect(p, PAGE, RW));
        write_code(p, i);
        check(!mprotect(p, PAGE, RX));
        check(call(p) == (int)i);
    }
    check(!munmap((char *)p + PAGE, PAGE));
    check(mprotect(p, 2 * PAGE, PROT_READ) == -1 && errno == ENOMEM);
    expect_fault(p, SIGSEGV, SEGV_ACCERR, 111);
    check(mmap(p, PAGE, RW, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == p);
    write_code(p, 64);
    expect_fault(p, SIGSEGV, SEGV_ACCERR, 111);
    check(!mprotect(p, PAGE, RX));
    check(call(p) == 64);
    /* Replacing an RX mapping with identical, non-executable bytes must
     * revoke the old permission proof independently of the byte check. */
    check(mmap(p, PAGE, RW, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == p);
    write_code(p, 64);
    expect_fault(p, SIGSEGV, SEGV_ACCERR, 111);
    check(!mprotect(p, PAGE, RX));
    check(call(p) == 64);
    uint32_t *replacement = mmap(NULL, PAGE, RW, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(replacement != MAP_FAILED);
    write_code(replacement, 64);
    check(mremap(replacement, PAGE, PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, p) == p);
    expect_fault(p, SIGSEGV, SEGV_ACCERR, 111);
    check(!mprotect(p, PAGE, RW | PROT_EXEC));
    p[0] = 0;
    __builtin___clear_cache((char *)p, (char *)(p + 1));
    expect_fault(p, SIGILL, ILL_ILLOPC, 111);
    /* A JIT can replace a live entry with a debug-only instruction.
     * Each trap must point to that entry, including after a cache hit. */
    for (unsigned el = 1; el <= 3; el++) {
        p[0] = 0xd4ade000u | el; /* DCPS1..3 #0x6f00 */
        __builtin___clear_cache((char *)p, (char *)(p + 1));
        expect_fault(p, SIGILL, ILL_ILLOPC, 111);
        expect_fault(p, SIGILL, ILL_ILLOPC, 111);
    }
    undefined_words(p);
    /* The translator's own immediates in the application's code: payment at
     * the gate and in a block, then the two return probes, which are told
     * apart by the words before them. */
    static const uint32_t immediates[] = {0x520, 0x524, 0x525, 0x526};
    for (unsigned i = 0; i < sizeof(immediates) / sizeof(immediates[0]); i++) {
        p[0] = 0xd4200000u | immediates[i] << 5; /* brk */
        __builtin___clear_cache((char *)p, (char *)(p + 1));
        expect_fault(p, SIGTRAP, TRAP_BRKPT, 111);
    }
    check(!munmap(p, PAGE));
    expect_fault(p, SIGSEGV, SEGV_MAPERR, 111);
    puts("DYNAMIC MAPPINGS");
    puts(fs.f_type == RAMFS_MAGIC ? "DYNAMIC RAMFS" : "DYNAMIC TMPFS");
    return 0;
}
