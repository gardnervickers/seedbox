/* Native PV subject for the root filesystem a boot archive unpacks into.
 * Lists every entry of the root in directory order with its metadata and a
 * content digest, then statfs, then the kernel's "Freeing initrd memory"
 * count, then fills free memory with anonymous pages and digests every file's
 * contents again. It prints positive results only; the test compares them. */
#define _GNU_SOURCE
#include <dirent.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/klog.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/sysinfo.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#define FNV_START 14695981039346656037ULL
static dev_t root_device;

static uint64_t fnv(uint64_t hash, const unsigned char *bytes, size_t length) {
    for (size_t i = 0; i < length; i++) hash = (hash ^ bytes[i]) * 1099511628211ULL;
    return hash;
}

static uint64_t contents(const char *path) {
    static unsigned char buffer[1 << 16];
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) { perror(path); exit(70); }
    uint64_t hash = FNV_START;
    for (;;) {
        ssize_t n = read(fd, buffer, sizeof buffer);
        if (n < 0) { perror(path); exit(71); }
        if (n == 0) break;
        hash = fnv(hash, buffer, (size_t)n);
    }
    close(fd);
    return hash;
}

/* Depth first, each directory in readdir order. With `list`, print one line
 * per entry; always fold every regular file's digest into *all. Entries on
 * another filesystem (proc, sys, dev mounts) are skipped. */
static void walk(const char *directory, int list, uint64_t *all) {
    DIR *d = opendir(directory);
    if (!d) { perror(directory); exit(72); }
    struct dirent *entry;
    while ((entry = readdir(d))) {
        if (!strcmp(entry->d_name, ".") || !strcmp(entry->d_name, "..")) continue;
        char path[PATH_MAX + 1];
        int length = snprintf(path, sizeof path, "%s/%s", strcmp(directory, "/") ? directory : "",
                              entry->d_name);
        if (length < 0 || length >= (int)sizeof path) exit(73);
        struct stat st;
        if (lstat(path, &st)) { perror(path); exit(74); }
        if (st.st_dev != root_device) continue;
        uint64_t digest = 0;
        if (S_ISREG(st.st_mode)) {
            digest = contents(path);
            *all = fnv(*all, (const unsigned char *)&digest, sizeof digest);
        }
        if (list) {
            printf("E %s ino=%" PRIu64 " mode=%o uid=%u gid=%u nlink=%" PRIu64 " size=%" PRId64
                   " mtime=%" PRId64 ".%09ld rdev=%u:%u",
                   path, (uint64_t)st.st_ino, st.st_mode, st.st_uid, st.st_gid,
                   (uint64_t)st.st_nlink, (int64_t)st.st_size, (int64_t)st.st_mtim.tv_sec,
                   st.st_mtim.tv_nsec, major(st.st_rdev), minor(st.st_rdev));
            if (S_ISREG(st.st_mode)) printf(" fnv=%016" PRIx64, digest);
            if (S_ISLNK(st.st_mode)) {
                char target[PATH_MAX + 1];
                ssize_t n = readlink(path, target, PATH_MAX);
                if (n < 0) { perror(path); exit(75); }
                target[n] = 0;
                printf(" target=%s", target);
            }
            putchar('\n');
        }
        if (S_ISDIR(st.st_mode)) walk(path, list, all);
    }
    closedir(d);
}

/* The page count of the kernel's "Freeing initrd memory: NK" line. */
static void freed(void) {
    int size = klogctl(10 /* SYSLOG_ACTION_SIZE_BUFFER */, NULL, 0);
    if (size <= 0) { perror("klogctl size"); exit(76); }
    char *log = calloc(1, (size_t)size + 1);
    if (!log) exit(77);
    int n = klogctl(3 /* SYSLOG_ACTION_READ_ALL */, log, size);
    if (n < 0) { perror("klogctl read"); exit(78); }
    const char *line = strstr(log, "Freeing initrd memory: ");
    if (!line) { fputs("no initrd free message\n", stderr); exit(79); }
    printf("FREED %lu\n", strtoul(line + strlen("Freeing initrd memory: "), NULL, 10));
    free(log);
}

/* Write anonymous pages until the kernel reports under 24 MiB free. */
static void fill(void) {
    unsigned long filled = 0;
    for (;;) {
        struct sysinfo info;
        if (sysinfo(&info)) { perror("sysinfo"); exit(80); }
        if ((uint64_t)info.freeram * info.mem_unit < (24u << 20)) break;
        unsigned char *memory = mmap(NULL, 1 << 20, PROT_READ | PROT_WRITE,
                                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (memory == MAP_FAILED) { perror("mmap"); exit(81); }
        for (unsigned i = 0; i < (1u << 20); i += 4096) memset(memory + i, 0xa5, 64);
        filled++;
    }
    printf("FILLED %lu MiB\n", filled);
}

int main(void) {
    struct stat root;
    if (stat("/", &root)) { perror("/"); return 82; }
    root_device = root.st_dev;
    uint64_t before = FNV_START, after = FNV_START;
    walk("/", 1, &before);
    struct statfs fs;
    if (statfs("/", &fs)) { perror("statfs"); return 83; }
    printf("S type=%lx bsize=%ld blocks=%" PRIu64 " bfree=%" PRIu64 " bavail=%" PRIu64
           " files=%" PRIu64 " ffree=%" PRIu64 " namelen=%ld frsize=%ld flags=%lx\n",
           (unsigned long)fs.f_type, (long)fs.f_bsize, (uint64_t)fs.f_blocks,
           (uint64_t)fs.f_bfree, (uint64_t)fs.f_bavail, (uint64_t)fs.f_files,
           (uint64_t)fs.f_ffree, (long)fs.f_namelen, (long)fs.f_frsize, (unsigned long)fs.f_flags);
    freed();
    fflush(stdout);
    fill();
    walk("/", 0, &after);
    printf("D before=%016" PRIx64 " after=%016" PRIx64 "\n", before, after);
    return 0;
}
