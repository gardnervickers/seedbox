/* Guest application for seedbox-machine-pv's guest_core test: report every
 * process the kernel lists in /proc, as "task-census N PID:COMM ...\n", then
 * wait for a signal that never comes, so the host can stop the guest with
 * the same processes. The host reads the same list from a core of the
 * stopped guest's kernel memory and must find exactly these. */
#include <ctype.h>
#include <dirent.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int by_pid(const void *a, const void *b) {
    return *(const int *)a - *(const int *)b;
}

int main(void) {
    static int pids[4096];
    int count = 0;
    DIR *proc = opendir("/proc");
    if (!proc) return 70;
    for (struct dirent *entry; (entry = readdir(proc)) && count < 4096;)
        if (isdigit((unsigned char)entry->d_name[0])) pids[count++] = atoi(entry->d_name);
    closedir(proc);
    qsort(pids, count, sizeof pids[0], by_pid);
    printf("task-census %d", count);
    for (int i = 0; i < count; i++) {
        char path[64], comm[32] = "";
        snprintf(path, sizeof path, "/proc/%d/comm", pids[i]);
        FILE *file = fopen(path, "r");
        if (!file || !fgets(comm, sizeof comm, file)) return 71;
        fclose(file);
        comm[strcspn(comm, "\n")] = 0;
        /* A space in a command would split the record; none is expected. */
        for (char *c = comm; *c; c++) if (*c == ' ') *c = '_';
        printf(" %d:%s", pids[i], comm);
    }
    printf("\n");
    fflush(stdout);
    for (;;) pause();
}
