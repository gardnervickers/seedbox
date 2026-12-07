/* A signal that arrives at an exit stub's final branch must still interrupt the
 * blocking syscall that the next fragment issues.  The main thread returns from a
 * function into a read() of an empty pipe over and over, so the return's exit stub
 * leads straight to the read; another thread interrupts every read with a signal
 * (no SA_RESTART) and waits for the handler to acknowledge it before sending the
 * next.  Natively every read fails with EINTR.  If the signal were left queued
 * across the read, the read would block for good.
 *
 * usage: stub_branch_signal SIGNALS
 */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

#define REQUIRE(c)                                                                  \
    do {                                                                            \
        if (!(c)) {                                                                 \
            fprintf(stderr, "%s:%d: %s errno=%d\n", __FILE__, __LINE__, #c, errno); \
            exit(1);                                                                \
        }                                                                           \
    } while (0)

static int pipefd[2], sig;
static pid_t main_tid;
static sem_t ack;
static _Atomic long handled;
static _Atomic int done;

static void
handler(int s, siginfo_t *si, void *uc)
{
    (void)s;
    (void)si;
    (void)uc;
    handled++;
    sem_post(&ack);
}

/* A separate, non-inlined function, so its return is an indirect branch whose
 * target fragment is the read below.
 */
static __attribute__((noinline)) int
one_more(int n)
{
    __asm__ volatile("" ::: "memory");
    return n + 1;
}

static void *
sender(void *arg)
{
    long n = (long)arg;
    for (long i = 0; i < n; i++) {
        REQUIRE(syscall(SYS_tgkill, getpid(), main_tid, sig) == 0);
        while (sem_wait(&ack) != 0)
            REQUIRE(errno == EINTR);
    }
    done = 1;
    char b = 1;
    REQUIRE(write(pipefd[1], &b, 1) == 1);
    return NULL;
}

int
main(int argc, char **argv)
{
    REQUIRE(argc == 2);
    long n = atol(argv[1]);
    REQUIRE(n > 0);
    sig = SIGRTMIN + 3;
    main_tid = (pid_t)syscall(SYS_gettid);
    struct sigaction a;
    memset(&a, 0, sizeof(a));
    a.sa_sigaction = handler;
    a.sa_flags = SA_SIGINFO; /* no SA_RESTART: every read fails with EINTR */
    sigemptyset(&a.sa_mask);
    REQUIRE(sigaction(sig, &a, NULL) == 0);
    REQUIRE(pipe(pipefd) == 0 && sem_init(&ack, 0, 0) == 0);
    pthread_t t;
    REQUIRE(pthread_create(&t, NULL, sender, (void *)n) == 0);
    long eintr = 0, calls = 0;
    char b;
    for (;;) {
        calls = one_more(calls);
        ssize_t r = read(pipefd[0], &b, 1);
        if (r == 1)
            break;
        REQUIRE(r < 0 && errno == EINTR);
        eintr++;
    }
    REQUIRE(pthread_join(t, NULL) == 0);
    REQUIRE(done && handled == n);
    printf("stub branch signal signals=%ld\n", n);
    printf("OK\n");
    return 0;
}
