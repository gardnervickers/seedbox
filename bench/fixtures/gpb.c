/* gpb: fixed-work guest-performance microbenchmarks (measurement only).
 *
 * seedbox-bench fixture, imported from the sv-perf-loop campaign's gpb (the
 * fixture behind the per-site IBL result: fib, indirect). Changes on import:
 * the work-window markers of window.h around each mode's work, GPB_ARG and
 * GPB_ARG2, up to two arguments for the program `exec` spawns (`exec-go`
 * spawns `go-work 0`, `exec-sh` spawns `sh -c true`), and GPB_RSS_MB, memory
 * the process touches before the window (`fork-rss` forks a large parent).
 *
 * Usage: gpb MODE N [MODE N ...]
 * Each MODE runs N units of fixed work and prints one line:
 *   gpb MODE N wall_ns=<CLOCK_MONOTONIC delta> check=<value>
 * The wall_ns figure is the guest's own clock (simulated time under Seedbox);
 * host-side timing is done by the harness. N=0 runs only setup.
 * Builds on Linux (static musl) and macOS (modes that need Linux-only calls
 * fall back or are skipped there).
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "window.h"

extern char **environ;

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

static volatile uint64_t sink;

/* --- pure CPU: tight integer loop (one small block per iteration) --- */
static uint64_t m_int(uint64_t n) {
    uint64_t x = 88172645463325252ull, acc = 0;
    for (uint64_t i = 0; i < n * 1000000ull; i++) {
        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
        acc += x * 0x9E3779B97F4A7C15ull;
    }
    return acc;
}

/* --- pure CPU: sha256 (big straight-line blocks), N MiB hashed --- */
static const uint32_t K[64] = {
    0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,
    0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
    0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,
    0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
    0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,
    0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
    0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,
    0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2};
#define ROR(x, n) (((x) >> (n)) | ((x) << (32 - (n))))
static void sha_block(uint32_t h[8], const uint8_t *p) {
    uint32_t w[64];
    for (int i = 0; i < 16; i++)
        w[i] = (uint32_t)p[4*i] << 24 | (uint32_t)p[4*i+1] << 16 | (uint32_t)p[4*i+2] << 8 | p[4*i+3];
    for (int i = 16; i < 64; i++) {
        uint32_t s0 = ROR(w[i-15], 7) ^ ROR(w[i-15], 18) ^ (w[i-15] >> 3);
        uint32_t s1 = ROR(w[i-2], 17) ^ ROR(w[i-2], 19) ^ (w[i-2] >> 10);
        w[i] = w[i-16] + s0 + w[i-7] + s1;
    }
    uint32_t a=h[0],b=h[1],c=h[2],d=h[3],e=h[4],f=h[5],g=h[6],hh=h[7];
    for (int i = 0; i < 64; i++) {
        uint32_t S1 = ROR(e,6) ^ ROR(e,11) ^ ROR(e,25);
        uint32_t ch = (e & f) ^ (~e & g);
        uint32_t t1 = hh + S1 + ch + K[i] + w[i];
        uint32_t S0 = ROR(a,2) ^ ROR(a,13) ^ ROR(a,22);
        uint32_t mj = (a & b) ^ (a & c) ^ (b & c);
        uint32_t t2 = S0 + mj;
        hh=g; g=f; f=e; e=d+t1; d=c; c=b; b=a; a=t1+t2;
    }
    h[0]+=a; h[1]+=b; h[2]+=c; h[3]+=d; h[4]+=e; h[5]+=f; h[6]+=g; h[7]+=hh;
}
static uint64_t m_sha(uint64_t n) {
    static uint8_t buf[1 << 16];
    for (size_t i = 0; i < sizeof buf; i++) buf[i] = (uint8_t)(i * 31 + 7);
    uint32_t h[8] = {0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19};
    for (uint64_t m = 0; m < n * 16; m++)
        for (size_t off = 0; off < sizeof buf; off += 64) sha_block(h, buf + off);
    return h[0] ^ ((uint64_t)h[7] << 32);
}

/* --- indirect branches: bytecode interpreter via function pointers --- */
typedef uint64_t (*op_fn)(uint64_t);
static uint64_t op0(uint64_t x) { return x + 1; }
static uint64_t op1(uint64_t x) { return x ^ 0x5555; }
static uint64_t op2(uint64_t x) { return x * 3; }
static uint64_t op3(uint64_t x) { return x >> 1 | x << 63; }
static uint64_t op4(uint64_t x) { return x - 7; }
static uint64_t op5(uint64_t x) { return ~x; }
static uint64_t op6(uint64_t x) { return x + (x >> 5); }
static uint64_t op7(uint64_t x) { return x ^ (x << 3); }
static op_fn ops[8] = {op0, op1, op2, op3, op4, op5, op6, op7};
static uint64_t m_indirect(uint64_t n) {
    uint8_t prog[4096];
    uint32_t r = 12345;
    for (int i = 0; i < 4096; i++) { r = r * 1103515245 + 12345; prog[i] = (r >> 16) & 7; }
    uint64_t x = 1;
    for (uint64_t i = 0; i < n * 1000000ull; i++) x = ops[prog[i & 4095]](x);
    return x;
}

/* --- calls/returns: recursive fib --- */
__attribute__((noinline)) static uint64_t fib(uint64_t k) {
    if (k < 2) return k;
    uint64_t a = fib(k - 1);
    __asm__ volatile("" : "+r"(a));
    return a + fib(k - 2);
}
static uint64_t m_fib(uint64_t n) {
    uint64_t acc = 0;
    for (uint64_t i = 0; i < n; i++) acc += fib(25); /* 242785 calls each */
    return acc;
}

/* --- memory: sequential sum over 256 MiB, N passes --- */
#define MEMSZ (256ull << 20)
static uint64_t *membuf;
static void mem_setup(void) {
    if (membuf) return;
    membuf = malloc(MEMSZ);
    for (size_t i = 0; i < MEMSZ / 8; i++) membuf[i] = i;
}
static uint64_t m_memseq(uint64_t n) {
    mem_setup();
    uint64_t acc = 0;
    for (uint64_t p = 0; p < n; p++)
        for (size_t i = 0; i < MEMSZ / 8; i += 4)
            acc += membuf[i] + membuf[i + 1] + membuf[i + 2] + membuf[i + 3];
    return acc;
}

/* --- memory: random pointer chase over 256 MiB, N million loads --- */
static uint64_t m_memrand(uint64_t n) {
    static uint32_t *chain;
    size_t len = MEMSZ / 4;
    if (!chain) {
        chain = malloc(MEMSZ);
        for (size_t i = 0; i < len; i++) chain[i] = (uint32_t)i;
        uint64_t s = 0x2545F4914F6CDD1Dull;
        /* Sattolo: one cycle through every slot. */
        for (size_t i = len - 1; i > 0; i--) {
            s ^= s << 13; s ^= s >> 7; s ^= s << 17;
            size_t j = s % i;
            uint32_t t = chain[i]; chain[i] = chain[j]; chain[j] = t;
        }
    }
    uint32_t p = 0;
    for (uint64_t i = 0; i < n * 1000000ull; i++) p = chain[p];
    return p;
}

/* --- syscalls: getppid --- */
static uint64_t m_getppid(uint64_t n) {
    uint64_t acc = 0;
    for (uint64_t i = 0; i < n * 100000ull; i++) acc += (uint64_t)getppid();
    return acc;
}

/* --- clock reads --- */
static uint64_t m_clock(uint64_t n) {
    uint64_t acc = 0;
    struct timespec ts;
    for (uint64_t i = 0; i < n * 100000ull; i++) {
        clock_gettime(CLOCK_MONOTONIC, &ts);
        acc += (uint64_t)ts.tv_nsec;
    }
    return acc;
}

/* --- pipe round trip within one process: write+read 64 bytes --- */
static uint64_t m_pipe(uint64_t n) {
    int fd[2];
    if (pipe(fd)) { perror("pipe"); exit(1); }
    char b[64] = {1};
    uint64_t acc = 0;
    for (uint64_t i = 0; i < n * 100000ull; i++) {
        if (write(fd[1], b, sizeof b) != sizeof b) exit(2);
        if (read(fd[0], b, sizeof b) != sizeof b) exit(3);
        acc += (uint8_t)b[0];
    }
    close(fd[0]); close(fd[1]);
    return acc;
}

/* --- small file I/O: 4 KiB pwrite + fdatasync, N thousand times --- */
static uint64_t m_fsync(uint64_t n) {
    const char *dir = getenv("GPB_DIR") ? getenv("GPB_DIR") : "/tmp";
    char path[256];
    snprintf(path, sizeof path, "%s/gpb-fsync.dat", dir);
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0644);
    if (fd < 0) { perror("open"); exit(1); }
    char b[4096];
    memset(b, 7, sizeof b);
    for (uint64_t i = 0; i < n * 1000ull; i++) {
        if (pwrite(fd, b, sizeof b, (off_t)((i % 256) * 4096)) != sizeof b) exit(2);
#ifdef __APPLE__
        fsync(fd);
#else
        fdatasync(fd);
#endif
    }
    close(fd);
    unlink(path);
    return n;
}

/* --- small file I/O without sync: open/write/close/unlink --- */
static uint64_t m_files(uint64_t n) {
    const char *dir = getenv("GPB_DIR") ? getenv("GPB_DIR") : "/tmp";
    char path[256], b[1024];
    memset(b, 3, sizeof b);
    for (uint64_t i = 0; i < n * 1000ull; i++) {
        snprintf(path, sizeof path, "%s/gpb-f%llu", dir, (unsigned long long)(i % 64));
        int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0644);
        if (fd < 0) { perror("open"); exit(1); }
        if (write(fd, b, sizeof b) != sizeof b) exit(2);
        close(fd);
        if (i % 64 == 63) for (int k = 0; k < 64; k++) {
            snprintf(path, sizeof path, "%s/gpb-f%d", dir, k);
            unlink(path);
        }
    }
    return n;
}

/* --- page faults: mmap 64 MiB anonymous, touch each page, munmap --- */
static uint64_t m_mmap(uint64_t n) {
    size_t sz = 64ull << 20;
    uint64_t acc = 0;
    long pg = sysconf(_SC_PAGESIZE);
    for (uint64_t i = 0; i < n; i++) {
        char *p = mmap(NULL, sz, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) { perror("mmap"); exit(1); }
        for (size_t off = 0; off < sz; off += (size_t)pg) p[off] = (char)off;
        acc += (uint8_t)p[sz - (size_t)pg];
        munmap(p, sz);
    }
    return acc;
}

/* --- threads: token ring through T threads with mutex/condvar --- */
#define RING 8
static pthread_mutex_t ring_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t ring_cv[RING];
static int ring_turn;
static uint64_t ring_left;
static void *ring_thread(void *arg) {
    int me = (int)(intptr_t)arg;
    pthread_mutex_lock(&ring_mu);
    for (;;) {
        while (ring_turn != me && ring_left) pthread_cond_wait(&ring_cv[me], &ring_mu);
        if (!ring_left) break;
        ring_left--;
        ring_turn = (me + 1) % RING;
        pthread_cond_signal(&ring_cv[ring_turn]);
    }
    for (int i = 0; i < RING; i++) pthread_cond_signal(&ring_cv[i]);
    pthread_mutex_unlock(&ring_mu);
    return NULL;
}
static uint64_t m_threads(uint64_t n) {
    pthread_t t[RING];
    for (int i = 0; i < RING; i++) pthread_cond_init(&ring_cv[i], NULL);
    ring_turn = 0;
    ring_left = n * 10000ull;
    for (int i = 0; i < RING; i++) pthread_create(&t[i], NULL, ring_thread, (void *)(intptr_t)i);
    for (int i = 0; i < RING; i++) pthread_join(t[i], NULL);
    return ring_left;
}

/* --- thread create/join churn --- */
static void *noop_thread(void *arg) { return arg; }
static uint64_t m_spawnthr(uint64_t n) {
    uint64_t acc = 0;
    for (uint64_t i = 0; i < n * 1000ull; i++) {
        pthread_t t;
        pthread_create(&t, NULL, noop_thread, (void *)(intptr_t)i);
        void *r;
        pthread_join(t, &r);
        acc += (uint64_t)(intptr_t)r;
    }
    return acc;
}

/* --- malloc churn --- */
static uint64_t m_malloc(uint64_t n) {
    void *slots[1024] = {0};
    uint64_t s = 1, acc = 0;
    for (uint64_t i = 0; i < n * 1000000ull; i++) {
        s ^= s << 13; s ^= s >> 7; s ^= s << 17;
        size_t k = s & 1023;
        free(slots[k]);
        size_t sz = 16 + (s >> 20) % 2048;
        slots[k] = malloc(sz);
        ((char *)slots[k])[0] = (char)i;
        acc += sz;
    }
    for (int k = 0; k < 1024; k++) free(slots[k]);
    return acc;
}

/* --- process spawn: posix_spawn /bin/true and wait --- */
static uint64_t m_exec(uint64_t n) {
    const char *prog = getenv("GPB_TRUE") ? getenv("GPB_TRUE") : "/bin/true";
    char *arg = getenv("GPB_ARG");
    char *argv[] = {(char *)prog, arg, arg ? getenv("GPB_ARG2") : NULL, NULL};
    uint64_t acc = 0;
    for (uint64_t i = 0; i < n * 10ull; i++) {
        pid_t pid;
        if (posix_spawn(&pid, prog, NULL, NULL, argv, environ)) { perror("spawn"); exit(1); }
        int st;
        waitpid(pid, &st, 0);
        acc += (uint64_t)st;
    }
    return acc;
}

/* --- fork + exit + wait (no exec) --- */
static uint64_t m_fork(uint64_t n) {
    uint64_t acc = 0;
    for (uint64_t i = 0; i < n * 10ull; i++) {
        pid_t pid = fork();
        if (pid == 0) _exit(0);
        int st;
        waitpid(pid, &st, 0);
        acc += (uint64_t)st;
    }
    return acc;
}

struct mode { const char *name; uint64_t (*fn)(uint64_t); };
static const struct mode modes[] = {
    {"int", m_int}, {"sha", m_sha}, {"indirect", m_indirect}, {"fib", m_fib},
    {"memseq", m_memseq}, {"memrand", m_memrand}, {"getppid", m_getppid},
    {"clock", m_clock}, {"pipe", m_pipe}, {"fsync", m_fsync}, {"files", m_files},
    {"mmap", m_mmap}, {"threads", m_threads}, {"spawnthr", m_spawnthr},
    {"malloc", m_malloc}, {"exec", m_exec}, {"fork", m_fork},
};

int main(int argc, char **argv) {
    if (argc < 3 || argc % 2 == 0) {
        fprintf(stderr, "usage: gpb MODE N [MODE N ...]\n");
        return 2;
    }
    setvbuf(stdout, NULL, _IOLBF, 0);
    /* Resident memory for every mode, touched before any window (fork-rss). */
    if (getenv("GPB_RSS_MB")) {
        size_t bytes = strtoull(getenv("GPB_RSS_MB"), NULL, 10) << 20;
        char *rss = malloc(bytes);
        if (!rss) { perror("malloc"); return 1; }
        for (size_t i = 0; i < bytes; i += 4096) rss[i] = (char)i;
        sink = (uint64_t)(uintptr_t)rss;
    }
    for (int a = 1; a + 1 < argc; a += 2) {
        const struct mode *m = NULL;
        for (size_t i = 0; i < sizeof modes / sizeof *modes; i++)
            if (!strcmp(modes[i].name, argv[a])) m = &modes[i];
        if (!m) { fprintf(stderr, "unknown mode %s\n", argv[a]); return 2; }
        uint64_t n = strtoull(argv[a + 1], NULL, 10);
        bench_mark("bench.start");
        uint64_t t0 = now_ns();
        uint64_t check = m->fn(n);
        uint64_t t1 = now_ns();
        bench_mark("bench.end");
        sink = check;
        printf("gpb %s %llu wall_ns=%llu check=%llu\n", m->name, (unsigned long long)n,
               (unsigned long long)(t1 - t0), (unsigned long long)check);
    }
    return 0;
}
