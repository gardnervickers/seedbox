/* Linux takes exactly the minor faults the page tables require.
 *
 * Each case writes pages whose read-only entries the processor has just used,
 * and which Linux makes writable before the write or on its fault. A processor
 * may keep the old translation and fault on it again. Linux counts that fault
 * in guest RAM, so whether it happens must not depend on the host.
 *
 * `forced` provokes it: a write through /proc/self/mem makes the entry
 * writable from inside the kernel, with no fault at the address to drop the
 * old translation. Intel processors then fault on it every time. */
#define _GNU_SOURCE
#include <sched.h>
#include <sys/mount.h>
#include <sys/resource.h>
#include <sys/stat.h>
#define SB_FIXTURE "FAULTS"
#include "guest_translator_support.h"

#define PAGES 64
#define PAGE 4096

static volatile unsigned char *pages;
static int memory;

static long minor_faults(void)
{
    /* Linux writes this after it reads the counts, so it must not itself be
     * on a page that still needs a fault; share() sees to that. */
    static struct rusage usage;
    require(!getrusage(RUSAGE_SELF, &usage));
    return usage.ru_minflt;
}

static int nothing(void)
{
    return 0;
}

/* A fork leaves every entry read-only, and the child's exit leaves this
 * process the only user of each page. */
static void share(void)
{
    require(in_child(nothing) == 0);
    minor_faults();
}

static void use(void)
{
    for (int i = 0; i < PAGES; i++)
        require(pages[i * PAGE] == 1);
}

static long write_faults(void)
{
    long before = minor_faults();
    for (int i = 0; i < PAGES; i++)
        pages[i * PAGE] = 1;
    return minor_faults() - before;
}

static long protect(void)
{
    require(!mprotect((void *)pages, PAGES * PAGE, PROT_READ));
    use();
    require(!mprotect((void *)pages, PAGES * PAGE, PROT_READ | PROT_WRITE));
    return write_faults();
}

static long copied(void)
{
    share();
    use();
    return write_faults();
}

static long forced(void)
{
    long faults = 0;
    share();
    for (int i = 0; i < PAGES; i++) {
        unsigned char byte = pages[i * PAGE];
        require(pwrite(memory, &byte, 1, (off_t)(uintptr_t)&pages[i * PAGE]) == 1);
        long before = minor_faults();
        pages[i * PAGE] = byte;
        faults += minor_faults() - before;
    }
    return faults;
}

static void expect(const char *what, long (*body)(void), long expected)
{
    /* The first round may also fault on this program's own pages. */
    body();
    for (int round = 0; round < 4; round++) {
        long faults = body();
        if (faults != expected)
            fprintf(stderr, SB_FIXTURE " %s: %ld faults, not %ld\n", what, faults, expected);
        check(what, faults == expected);
    }
}

int main(void)
{
    require(!mkdir("/proc", 0555) || errno == EEXIST);
    require(!mount("proc", "/proc", "proc", 0, NULL) || errno == EBUSY);
    require((memory = open("/proc/self/mem", O_RDWR | O_CLOEXEC)) >= 0);
    pages = mmap(NULL, PAGES * PAGE, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(pages != MAP_FAILED);
    for (int i = 0; i < PAGES; i++)
        pages[i * PAGE] = 1;
    sb_begin();
    expect("made writable by mprotect", protect, 0);
    expect("written after a fork", copied, PAGES);
    expect("made writable by a forced write", forced, 0);
    return sb_end();
}
