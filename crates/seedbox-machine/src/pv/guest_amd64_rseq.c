/* Observe logical x86 syscall and rseq PCs in real Linux signal frames.
 * Named for what it pins down, so that the signal family owns the
 * `signals` fixture name on both architectures. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <ucontext.h>
#include <unistd.h>

#define CHECK(test) do { if (!(test)) { \
    fprintf(stderr, "rseq check at line %d failed, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

struct area {
    uint32_t cpu_id_start, cpu_id;
    uint64_t cs;
    uint32_t flags;
    uint32_t reserved[3];
};
struct critical {
    uint32_t version, flags;
    uint64_t start, length, abort;
};
static _Alignas(32) struct area registration;
static _Alignas(32) struct critical descriptor;
static volatile sig_atomic_t handled, restart;
static int ack[2], payload[2];
static pid_t tid;
extern int attempt(struct area *, struct critical *, int);
extern long receive(int, char *);
extern char begin_cs[], before_commit[], after_commit[], resume[], abort_ip[];
extern char read_ip[], read_end[];

__asm__(".text\n"
        "attempt: mov %rsi,8(%rdi)\n"
        "begin_cs: test %edx,%edx\n"
        "jnz commit\n"
        "before_commit: ud2\n"
        "commit: mov $1,%eax\n"
        "after_commit: ud2\n"
        "resume: ret\n"
        ".long 0x53053053\n"
        "abort_ip: xor %eax,%eax\n"
        "ret\n"
        "receive: mov $1,%edx\n"
        "xor %eax,%eax\n"
        "read_ip: syscall\n"
        "read_end: ret\n");

static void handler(int sig, siginfo_t *info, void *opaque)
{
    greg_t *g = ((ucontext_t *)opaque)->uc_mcontext.gregs;
    if (sig == SIGILL) {
        if (info->si_addr != (handled ? after_commit : before_commit) ||
            g[REG_RIP] != (greg_t)(handled ? after_commit : abort_ip) || registration.cs)
            _exit(10);
        if (handled)
            g[REG_RIP] = (greg_t)resume;
    } else {
        if (g[REG_RIP] != (greg_t)(restart ? read_ip : read_end) ||
            g[REG_RAX] != (restart ? SYS_read : -EINTR) ||
            g[REG_RDI] != payload[0] || g[REG_RCX] != (greg_t)read_end)
            _exit(11);
        if (restart && write(ack[1], "a", 1) != 1)
            _exit(12);
    }
    ++handled;
}

static void critical_section(void)
{
    descriptor.start = (uintptr_t)begin_cs;
    descriptor.length = (uintptr_t)after_commit - (uintptr_t)begin_cs;
    descriptor.abort = (uintptr_t)abort_ip;
    CHECK(!syscall(SYS_rseq, &registration, sizeof(registration), 0, 0x53053053));
    CHECK(!attempt(&registration, &descriptor, 0) && handled == 1);
    CHECK(attempt(&registration, &descriptor, 1) == 1 && handled == 2);
    CHECK(!syscall(SYS_rseq, &registration, sizeof(registration), 1, 0x53053053));
}

/* The reader must actually be blocked in the application read. Procfs
 * also checks that Linux sees the original syscall return address. */
static void *sender(void *unused)
{
    (void)unused;
    char path[80], buf[256];
    snprintf(path, sizeof(path), "/proc/self/task/%d/syscall", tid);
    for (int n = 0; n < 2; ++n) {
        for (;;) {
            int fd = open(path, O_RDONLY);
            CHECK(fd >= 0);
            ssize_t len = read(fd, buf, sizeof(buf) - 1);
            CHECK(len > 0 && !close(fd));
            buf[len] = 0;
            long nr;
            unsigned long args[6], sp, ip;
            if (sscanf(buf, "%ld %lx %lx %lx %lx %lx %lx %lx %lx", &nr,
                       &args[0], &args[1], &args[2], &args[3], &args[4], &args[5],
                       &sp, &ip) == 9 && nr == SYS_read && args[0] == (unsigned long)payload[0]) {
                CHECK(ip == (uintptr_t)read_end);
                break;
            }
            CHECK(!sched_yield());
        }
        CHECK(!syscall(SYS_tgkill, getpid(), tid, SIGUSR1));
        CHECK(read(ack[0], buf, 1) == 1);
    }
    CHECK(write(payload[1], "p", 1) == 1);
    return NULL;
}

int main(void)
{
    struct sigaction action = {.sa_sigaction = handler, .sa_flags = SA_SIGINFO};
    sigemptyset(&action.sa_mask);
    CHECK(!sigaction(SIGILL, &action, NULL));
    critical_section();
    CHECK(!mkdir("/proc", 0755) || errno == EEXIST);
    CHECK(!mount("proc", "/proc", "proc", 0, NULL) || errno == EBUSY);
    CHECK(!pipe(ack) && !pipe(payload));
    tid = syscall(SYS_gettid);
    CHECK(!sigaction(SIGUSR1, &action, NULL));
    pthread_t thread;
    CHECK(!pthread_create(&thread, NULL, sender, NULL));
    char byte;
    CHECK(receive(payload[0], &byte) == -EINTR && handled == 3);
    restart = 1;
    action.sa_flags |= SA_RESTART;
    CHECK(!sigaction(SIGUSR1, &action, NULL));
    CHECK(write(ack[1], "a", 1) == 1);
    CHECK(receive(payload[0], &byte) == 1 && byte == 'p' && handled == 4);
    CHECK(!pthread_join(thread, NULL));
    puts("DYNAMIC RSEQ");
    return 0;
}
