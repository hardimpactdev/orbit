/* Preload only in the disposable PHP and Rust processes. Never alter monotonic time. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static int fixture_seconds(time_t *seconds)
{
    const char *path = getenv("DOCUMENTS_FIXTURE_CLOCK");
    if (!path) {
        return 0;
    }
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        return 0;
    }
    char text[32] = {0};
    ssize_t length = read(fd, text, sizeof(text) - 1);
    close(fd);
    if (length <= 0) {
        return 0;
    }
    char *end;
    long long value = strtoll(text, &end, 10);
    if (end == text || (*end != '\n' && *end != '\0') || value <= 0) {
        return 0;
    }
    *seconds = (time_t) value;
    return 1;
}

int clock_gettime(clockid_t clock, struct timespec *result)
{
    time_t seconds;
    if (clock == CLOCK_REALTIME && fixture_seconds(&seconds)) {
        *result = (struct timespec) {seconds, 0};
        return 0;
    }
    int (*real)(clockid_t, struct timespec *) = dlsym(RTLD_NEXT, "clock_gettime");
    return real(clock, result);
}

int gettimeofday(struct timeval *result, void *zone)
{
    time_t seconds;
    if (!zone && fixture_seconds(&seconds)) {
        *result = (struct timeval) {seconds, 0};
        return 0;
    }
    int (*real)(struct timeval *, void *) = dlsym(RTLD_NEXT, "gettimeofday");
    return real(result, zone);
}

time_t time(time_t *result)
{
    time_t seconds;
    if (fixture_seconds(&seconds)) {
        if (result) {
            *result = seconds;
        }
        return seconds;
    }
    time_t (*real)(time_t *) = dlsym(RTLD_NEXT, "time");
    return real(result);
}

/* The PHP PDO uses the system SQLite. Record only transaction control and the identity
 * probe. The Rust executable traces its own retained SQLite handle. */
struct sqlite3;
struct sqlite3_stmt;
static const char *(*statement_sql)(struct sqlite3_stmt *);
static long long (*changes)(struct sqlite3 *);

static int record_statement(unsigned event, void *context, void *statement, void *sql)
{
    const char *file = getenv("DOCUMENTS_FIXTURE_PDO_LOG");
    const char *text = event == 1 ? sql : statement_sql(statement);
    if (!file || !text) {
        return 0;
    }
    const char *entry = NULL;
    char affected[64];
    if (event == 2) {
        if (!strncasecmp(text, "delete from \"settings\"", 22)) {
            snprintf(affected, sizeof(affected), "settings_delete_affected %lld\n", changes(context));
            entry = affected;
        }
    } else if (!strcasecmp(text, "PRAGMA database_list")) {
        entry = "identity\n";
    } else if (!strncasecmp(text, "BEGIN", 5)) {
        entry = "begin\n";
    } else if (!strncasecmp(text, "COMMIT", 6)) {
        entry = "commit\n";
    } else if (!strncasecmp(text, "ROLLBACK", 8)) {
        entry = "rollback\n";
    }
    if (entry) {
        int fd = open(file, O_WRONLY | O_APPEND | O_CREAT | O_CLOEXEC, 0600);
        if (fd >= 0) {
            (void) write(fd, entry, strlen(entry));
            close(fd);
        }
    }
    return 0;
}

int sqlite3_open_v2(const char *path, struct sqlite3 **db, int flags, const char *vfs)
{
    void *library = dlopen("libsqlite3.so.0", RTLD_LAZY | RTLD_NOLOAD);
    if (!library) {
        return 1;
    }
    int (*open_db)(const char *, struct sqlite3 **, int, const char *) = dlsym(library, "sqlite3_open_v2");
    int (*trace)(struct sqlite3 *, unsigned, int (*)(unsigned, void *, void *, void *), void *) =
        dlsym(library, "sqlite3_trace_v2");
    int status = open_db(path, db, flags, vfs);
    if (status == 0 && getenv("DOCUMENTS_FIXTURE_PDO_LOG")) {
        statement_sql = dlsym(library, "sqlite3_sql");
        changes = dlsym(library, "sqlite3_changes64");
        trace(*db, 3, record_statement, *db);
    }
    dlclose(library);
    return status;
}
