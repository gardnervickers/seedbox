/* Work-window markers for seedbox-bench (measurement only, never a test).
 *
 * Under a PV machine the guest's clock is simulated, so the host times the
 * window: the fixture writes the declared break names `bench.start` and
 * `bench.end` to /dev/seedbox/break, and the machine stops at each write until
 * the host resumes it. Outside PV (drrun in Colima) the device is absent and
 * the fixture's own CLOCK_MONOTONIC window is the measurement. */
#ifndef SEEDBOX_BENCH_WINDOW_H
#define SEEDBOX_BENCH_WINDOW_H
#include <fcntl.h>
#include <stdint.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static inline void bench_mark(const char *name) {
    int fd = open("/dev/seedbox/break", O_WRONLY | O_CLOEXEC);
    if (fd < 0) return;
    ssize_t ignored = write(fd, name, strlen(name));
    (void)ignored;
    close(fd);
}

static inline uint64_t bench_now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}
#endif
