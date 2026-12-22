/* What exec, exit and seccomp do to a translated process.
 *
 * A committed exec must start afresh: the new image gets a cache whose count
 * is below the one its predecessor had reached, while every other task that
 * shared the old cache is either gone or, after a vfork, still using it. A
 * refused exec must leave the cache as it was. The exec comes from the
 * leader, from another thread, from another thread after an exec Linux
 * refused, from a memfd image and from a vfork child. Each new image judges
 * its own cache and reports through its exit status.
 *
 * Three edges follow. Realtime signals queued before an exec must reach the
 * new image's handler with frames that name its own system call. A process
 * must be able to exit while its threads create more threads, some of which
 * have not yet returned to user mode. And a seccomp SIGSYS must name the
 * application's system call, never a translator address: an emulator uses
 * si_call_addr to find the instruction it is standing in for. */
#define _GNU_SOURCE
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <stddef.h>
#include <stdlib.h>
#include <ucontext.h>
#define SB_FIXTURE "EXEC"
#include "guest_translator_support.h"

#if defined(__aarch64__)
#define FRAME_PC(uc) ((uintptr_t)((const ucontext_t *)(uc))->uc_mcontext.pc)
#define FRAME_RESULT(uc) ((uc)->uc_mcontext.regs[0])
#else
#define FRAME_PC(uc) ((uintptr_t)((const ucontext_t *)(uc))->uc_mcontext.gregs[REG_RIP])
#define FRAME_RESULT(uc) ((uc)->uc_mcontext.gregs[REG_RAX])
#endif

/* The one system call site the frames below must name. */
long site_call(long number, long a, long b, long c, long d);
extern const char site_after[];
#if defined(__aarch64__)
__asm__(".text\n.p2align 2\n.type site_call,%function\n"
        "site_call:\n mov x8, x0\n mov x0, x1\n mov x1, x2\n mov x2, x3\n mov x3, x4\n"
        " svc #0\n"
        ".globl site_after\n"
        "site_after: ret\n"
        ".size site_call,.-site_call\n");
#else
__asm__(".text\n.p2align 4\n.type site_call,@function\n"
        "site_call:\n mov %rdi,%rax\n mov %rsi,%rdi\n mov %rdx,%rsi\n mov %rcx,%rdx\n"
        " mov %r8,%r10\n syscall\n"
        ".globl site_after\n"
        "site_after: ret\n"
        ".size site_call,.-site_call\n");
#endif

/* ---- Exec. */
enum { LEADER, THREAD, AFTER_REFUSAL, MEMFD, SHAPES };
static const char *const shape_name[SHAPES] = {
    "exec by the leader", "exec by another thread", "exec by another thread after a refusal",
    "exec of a memfd image"};
static int shape;
static char *self;
static const char *role = "cache";
static char *const no_environment[] = {NULL};

/* Rewrites that put an image's count above any new image's at its start. */
#define PREDECESSOR 1000

/* A file with execute permission and no format Linux recognizes. */
#define UNKNOWN "/unknown-format"

static int memfd_image(void)
{
    static char buffer[65536];
    ssize_t got;
    int source = open(self, O_RDONLY | O_CLOEXEC);
    int image = (int)syscall(SYS_memfd_create, "exec", 0u);
    require(source >= 0 && image >= 0);
    while ((got = read(source, buffer, sizeof(buffer))) > 0)
        require(write(image, buffer, (size_t)got) == got);
    require(!got && !close(source));
    return image;
}

/* Replaces this process with a new image that is told this one's count. */
static void replace(void)
{
    char text[24];
    char *arguments[] = {self, (char *)role, text, NULL};
    require(rewrite_rounds(PREDECESSOR));
    uint64_t before = counter().compiled;
    if (shape == AFTER_REFUSAL) {
        require(execve(UNKNOWN, arguments, no_environment) == -1 && errno == ENOEXEC);
        if (counter().compiled < before || !rewrite_rounds(16))
            _exit(40);
    }
    snprintf(text, sizeof(text), "%llu", (unsigned long long)before);
    if (shape == MEMFD)
        syscall(SYS_execveat, memfd_image(), "", arguments, no_environment, AT_EMPTY_PATH);
    else
        execve(self, arguments, no_environment);
    _exit(41);
}

static void *replacing_thread(void *argument)
{
    replace();
    return argument;
}

/* Nothing stores here: whoever waits is there for the exec to destroy. */
static volatile uint32_t never, sibling_started;

static void *sibling(void *argument)
{
    __atomic_store_n(&sibling_started, 1, __ATOMIC_RELEASE);
    futex_wake(&sibling_started);
    futex_wait_while(&never, 0);
    return argument;
}

static void sibling_ready(void)
{
    pthread_t thread;
    require(!pthread_create(&thread, NULL, sibling, NULL));
    futex_wait_while(&sibling_started, 0);
}

static int exec_shape(void)
{
    pthread_t thread;
    sibling_ready();
    if (shape == LEADER)
        replace();
    require(!pthread_create(&thread, NULL, replacing_thread, NULL));
    futex_wait_while(&never, 0);
    return 42;
}

static pid_t __attribute__((noinline)) vfork_and_exec(char **arguments)
{
    pid_t pid = vfork();
    if (!pid) {
        execve(self, arguments, no_environment);
        _exit(43);
    }
    return pid;
}

/* The child shares this cache until its exec, which must only drop its use. */
static int vfork_exec(void)
{
    char text[24];
    char *arguments[] = {self, (char *)"cache", text, NULL};
    int status = -1;
    require(rewrite_rounds(PREDECESSOR));
    uint64_t before = counter().compiled;
    snprintf(text, sizeof(text), "%llu", (unsigned long long)before);
    pid_t pid = vfork_and_exec(arguments);
    require(pid > 0 && waitpid(pid, &status, 0) == pid);
    return !status && counter().compiled >= before && rewrite_rounds(16);
}

/* ---- Realtime signals queued before an exec. */
#define QUEUED 3
#define QUEUED_SIGNAL (SIGRTMIN + 4)
static volatile sig_atomic_t queued_seen, queued_bad;

static void on_queued(int sig, siginfo_t *info, void *context)
{
    queued_bad |= sig != QUEUED_SIGNAL || info->si_code != SI_QUEUE ||
        info->si_value.sival_int != 11 + queued_seen ||
        FRAME_PC(context) != (uintptr_t)site_after || FRAME_RESULT((ucontext_t *)context) != 0;
    queued_seen++;
}

static uint64_t queued_mask(void)
{
    return 1ull << (QUEUED_SIGNAL - 1);
}

static int queue_then_exec(void)
{
    uint64_t mask = queued_mask();
    require(!site_call(SYS_rt_sigprocmask, SIG_BLOCK, (long)&mask, 0, 8));
    for (int i = 0; i < QUEUED; i++)
        require(!sigqueue(getpid(), QUEUED_SIGNAL, (union sigval){.sival_int = 11 + i}));
    role = "queued";
    shape = LEADER;
    return exec_shape();
}

/* The new image: all of them are delivered as one system call returns. */
static int queued_image(void)
{
    uint64_t mask = queued_mask();
    struct sigaction action = {.sa_sigaction = on_queued, .sa_flags = SA_SIGINFO};
    require(!sigaction(QUEUED_SIGNAL, &action, NULL));
    long result = site_call(SYS_rt_sigprocmask, SIG_UNBLOCK, (long)&mask, 0, 8);
    if (result || queued_bad || queued_seen != QUEUED) {
        fprintf(stderr, "queued result=%ld bad=%d seen=%d\n", result, (int)queued_bad,
                (int)queued_seen);
        return 0;
    }
    return 1;
}

/* ---- Exit while other threads keep creating threads. */
#define SPAWNERS 2
#define LIVE_LEAVES 8
#define CREATED 64
static sem_t enough, slots;
static int created;

static void wait_for(sem_t *semaphore)
{
    while (sem_wait(semaphore))
        require(errno == EINTR);
}

static void *leaf(void *argument)
{
    require(!sem_post(&slots));
    return argument;
}

static void *spawner(void *argument)
{
    pthread_t thread;
    for (;;) {
        wait_for(&slots);
        int rc = pthread_create(&thread, argument, leaf, NULL);
        /* Leaves that have posted may not have released their stacks yet. */
        require(!rc || rc == EAGAIN);
        if (rc)
            require(!sem_post(&slots));
        else if (__atomic_add_fetch(&created, 1, __ATOMIC_RELAXED) == CREATED)
            require(!sem_post(&enough));
    }
    return NULL;
}

static int exit_while_creating(void)
{
    pthread_t thread;
    /* The spawners still read it while this process exits. */
    static pthread_attr_t detached;
    require(!pthread_attr_init(&detached) &&
            !pthread_attr_setdetachstate(&detached, PTHREAD_CREATE_DETACHED));
    require(!sem_init(&enough, 0, 0) && !sem_init(&slots, 0, LIVE_LEAVES));
    for (int i = 0; i < SPAWNERS; i++)
        require(!pthread_create(&thread, NULL, spawner, &detached));
    wait_for(&enough);
    return 7;
}

static int exits(void)
{
    int good = 0;
    for (int round = 0; round < 10; round++)
        good += in_child(exit_while_creating) == 7 << 8;
    return good == 10;
}

/* ---- A seccomp SIGSYS. */
#define EMULATED 1234
static volatile sig_atomic_t sigsys_seen, sigsys_bad;

static void on_sigsys(int sig, siginfo_t *info, void *context)
{
    ucontext_t *frame = context;
    uintptr_t pc = FRAME_PC(frame), call = (uintptr_t)info->si_call_addr;
    /* si_code 1 is SYS_SECCOMP. */
    if (sig != SIGSYS || info->si_code != 1 || info->si_syscall != SYS_getppid ||
        pc != (uintptr_t)site_after || call != (uintptr_t)site_after) {
        if (!sigsys_bad)
            fprintf(stderr, "sigsys code=%d number=%d pc=%#lx call=%#lx want=%#lx\n",
                    info->si_code, info->si_syscall, (unsigned long)pc, (unsigned long)call,
                    (unsigned long)(uintptr_t)site_after);
        sigsys_bad = 1;
    }
    sigsys_seen++;
    FRAME_RESULT(frame) = EMULATED;
}

static int sigsys(void)
{
    struct sigaction action = {.sa_sigaction = on_sigsys, .sa_flags = SA_SIGINFO};
    struct sock_filter filter[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getppid, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog program = {sizeof(filter) / sizeof(filter[0]), filter};
    const int rounds = 20;
    int emulated = 0;
    require(!sigaction(SIGSYS, &action, NULL) && !prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) &&
            !prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &program));
    for (int round = 0; round < rounds; round++)
        emulated += site_call(SYS_getppid, 0, 0, 0, 0) == EMULATED;
    return sigsys_bad || sigsys_seen != rounds || emulated != rounds;
}

int main(int argc, char **argv)
{
    self = argv[0];
    if (argc == 3) {
        int own = own_cache(strtoull(argv[2], NULL, 10));
        return !(own && (strcmp(argv[1], "queued") || queued_image()));
    }
    int fd = open(UNKNOWN, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0755);
    require(fd >= 0 && write(fd, "none", 4) == 4 && !close(fd));
    sb_begin();
    for (shape = 0; shape < SHAPES; shape++)
        check(shape_name[shape], !in_child(exec_shape));
    check("exec by a vfork child leaves its parent the cache", vfork_exec());
    check("signals queued before an exec reach the new image", !in_child(queue_then_exec));
    check("exit while threads are being created", exits());
    check("a seccomp SIGSYS names the application's system call", !in_child(sigsys));
    return sb_end();
}
