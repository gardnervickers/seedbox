#define _GNU_SOURCE
#include "guest_application.h"
#include "guest_launch_path.h"
#include <grp.h>
#include <pwd.h>
#include <stdint.h>
#include <limits.h>
#ifdef SBX_PV_TRANSLATOR
#include <sys/prctl.h>
#if defined(__x86_64__)
#include "amd64.h"
#else
#include "dynamic.h"
#endif
extern _Bool sbx_decode_launch(const unsigned char header[16], uint32_t *period, uint32_t *size);
#endif
extern char **environ;

static int exact(int fd, void *buffer, size_t length) {
    unsigned char *bytes = buffer;
    while (length) {
        ssize_t count = read(fd, bytes, length);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) { if (!count) errno = EINVAL; return -1; }
        bytes += count; length -= (size_t)count;
    }
    return 0;
}
static int count(int fd, uint32_t *out) {
    unsigned char bytes[4];
    if (exact(fd, bytes, sizeof(bytes))) return -1;
    *out = (uint32_t)bytes[0] | (uint32_t)bytes[1] << 8 |
           (uint32_t)bytes[2] << 16 | (uint32_t)bytes[3] << 24;
    return 0;
}
static int text(int fd, char **out) {
    uint32_t length;
    if (count(fd, &length)) return -1;
    if (length > 16 * 1024 * 1024) { errno = E2BIG; return -1; }
    char *value = malloc((size_t)length + 1);
    if (!value) return -1;
    if (exact(fd, value, length)) { int error = errno; free(value); errno = error; return -1; }
    if (memchr(value, 0, length)) { free(value); errno = EINVAL; return -1; }
    value[length] = 0; *out = value; return 0;
}
static int list(int fd, char ***out) {
    uint32_t length;
    if (count(fd, &length)) return -1;
    if (length > 65536) { errno = E2BIG; return -1; }
    char **values = calloc((size_t)length + 1, sizeof(*values));
    if (!values) return -1;
    *out = values;
    for (uint32_t i = 0; i < length; ++i) if (text(fd, &values[i])) return -1;
    return 0;
}
static void free_list(char **values) {
    if (!values) return;
    for (char **item = values; *item; ++item) free(*item);
    free(values);
}
void sbx_application_destroy(struct sbx_application *application) {
#ifdef SBX_PV_TRANSLATOR
    free(application->compiler);
#endif
    free_list(application->arguments); free_list(application->environment);
    free(application->working_directory); free(application->user);
    memset(application, 0, sizeof(*application));
}
int sbx_application_load(struct sbx_application *application, const char *path) {
    memset(application, 0, sizeof(*application));
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return -1;
    static const unsigned char recipe[8] = "SBXAPP3";
    unsigned char header[16];
    int result = exact(fd, header, sizeof(recipe));
#ifdef SBX_PV_TRANSLATOR
    if (!result && memcmp(header, recipe, sizeof(recipe))) {
        result = exact(fd, header + sizeof(recipe), sizeof(header) - sizeof(recipe));
        if (!result && !sbx_decode_launch(header, &application->period, &application->compiler_size)) {
            errno = EINVAL; result = -1;
        }
        if (!result && application->compiler_size) {
            application->compiler = malloc(application->compiler_size);
            if (!application->compiler) result = -1;
        }
        if (!result && application->compiler) result = exact(fd, application->compiler, application->compiler_size);
        if (!result) result = exact(fd, header, sizeof(recipe));
    }
#endif
    if (!result && memcmp(header, recipe, sizeof(recipe))) { errno = EINVAL; result = -1; }
    if (!result) result = list(fd, &application->arguments);
    if (!result) result = list(fd, &application->environment);
    if (!result) result = text(fd, &application->working_directory);
    if (!result) result = text(fd, &application->user);
    if (!result && (!application->arguments[0] || !application->arguments[0][0] ||
                    application->working_directory[0] != '/')) { errno = EINVAL; result = -1; }
    if (!result) for (char **item = application->environment; *item; ++item) {
        char *equals = strchr(*item, '=');
        if (!equals || equals == *item) { errno = EINVAL; result = -1; break; }
    }
    if (!result) {
        unsigned char tail; ssize_t size;
        do { size = read(fd, &tail, 1); } while (size < 0 && errno == EINTR);
        if (size != 0) { if (size > 0) errno = EINVAL; result = -1; }
    }
    int error = errno; close(fd);
    if (result) sbx_application_destroy(application);
    errno = error; return result;
}
static int credentials(const char *user) {
    if (!*user) return 0;
    char *copy = strdup(user);
    if (!copy) return -1;
    char *group = strchr(copy, ':'); if (group) *group++ = 0;
    struct passwd *pw = getpwnam(copy);
    char *end = NULL; errno = 0; unsigned long number = strtoul(copy, &end, 10);
    uid_t uid; gid_t gid;
    if (pw) { uid = pw->pw_uid; gid = pw->pw_gid; }
    else if (*copy && end && !*end && !errno && number < UINT32_MAX) {
        uid = (uid_t)number; pw = getpwuid(uid); gid = pw ? pw->pw_gid : 0;
    } else { free(copy); errno = EINVAL; return -1; }
    if (group) {
        struct group *gr = getgrnam(group); errno = 0; number = strtoul(group, &end, 10);
        if (gr) gid = gr->gr_gid;
        else if (*group && !*end && !errno && number < UINT32_MAX) gid = (gid_t)number;
        else { free(copy); errno = EINVAL; return -1; }
    }
    if (uid == (uid_t)-1 || gid == (gid_t)-1) { free(copy); errno = EINVAL; return -1; }
    int result = pw && !group ? initgroups(pw->pw_name, gid) : setgroups(0, NULL);
    free(copy);
    return result || setgid(gid) || setuid(uid) ? -1 : 0;
}
int sbx_application_exec(struct sbx_application *application) {
    if (chdir(application->working_directory) || credentials(application->user)) return errno;
    environ = application->environment;
    /* The guest library tells an unreachable socket from running outside Seedbox. */
    if (application->guest_socket && setenv("SEEDBOX_GUEST_SOCKET", application->guest_socket, 1))
        return errno;
#ifdef SBX_PV_TRANSLATOR
    /* Final credentials and environment are already installed. Normal
     * PATH retries, interpreters and exec errors remain Linux's job. */
#if defined(__x86_64__)
    if (application->period &&
        prctl(SB_ARM_AMD64, (unsigned long)application->period, 0UL, 0UL, 0UL)) return errno;
#else
    if (application->compiler &&
        prctl(SB_ARM_DYNAMIC, (unsigned long)application->period, application->compiler,
              (unsigned long)application->compiler_size, 0UL)) return errno;
#endif
#endif
    /* Native exec semantics permit execute-only ELF files and handle PATH
     * candidates before any optional userspace header inspection. musl's
     * execvp does not supply the legacy no-shebang shell fallback. */
    execvp(application->arguments[0], application->arguments);
    if (errno != ENOEXEC) return errno;
    char **arguments = sbx_script_arguments(application->arguments);
    if (!arguments) return errno;
    execvp(arguments[0], arguments);
    return errno;
}
