/* Fixture-only fault injection at the executor's conditional symlink publication. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define LINK_DIR "/opt/orbit-clients/bin"
#define LINK LINK_DIR "/proof-client"

static int matches(const char *scenario) {
    const char *selected = getenv("RELEASE_PROOF_SCENARIO");
    return selected && !strcmp(selected, scenario);
}

static int interrupt(void) {
    const char *base = getenv("RELEASE_PROOF_BASE");
    if (base && !strncmp(base, "/home/orbit/slice-a-stage.", sizeof "/home/orbit/slice-a-stage." - 1)) {
        char reached[PATH_MAX], resume[PATH_MAX];
        snprintf(reached, sizeof reached, "%s/reached", base);
        snprintf(resume, sizeof resume, "%s/resume", base);
        int fd = open(reached, O_WRONLY | O_CREAT | O_EXCL, 0644);
        if (fd >= 0) {
            close(fd);
            for (int i = 0; i < 300 && access(resume, F_OK) != 0; ++i)
                usleep(100000);
        }
    }
    errno = EIO;
    return -1;
}

int lchown(const char *path, uid_t owner, gid_t group) {
    int (*real_lchown)(const char *, uid_t, gid_t) = dlsym(RTLD_NEXT, "lchown");
    if (matches("before-publication") && !strncmp(path, "/proc/self/fd/", 14)) {
        char scratch[PATH_MAX];
        if (realpath(path, scratch) && !strncmp(scratch, "/opt/orbit-clients/proof-client/1.0.0-engine-", sizeof "/opt/orbit-clients/proof-client/1.0.0-engine-" - 1)
            && strstr(path, "/.entry.link-"))
            return interrupt();
    }
    return real_lchown(path, owner, group);
}

int fsync(int fd) {
    int (*real_fsync)(int) = dlsym(RTLD_NEXT, "fsync");
    int result = real_fsync(fd);
    if (result == 0 && matches("after-publication") && access(LINK, F_OK) == 0) {
        char descriptor[64], path[PATH_MAX];
        snprintf(descriptor, sizeof descriptor, "/proc/self/fd/%d", fd);
        ssize_t size = readlink(descriptor, path, sizeof path - 1);
        if (size >= 0) {
            path[size] = '\0';
            if (!strcmp(path, LINK_DIR))
                return interrupt();
        }
    }
    return result;
}
