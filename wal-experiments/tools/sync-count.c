/*
 * Count fsync/fdatasync calls made by a benchmark child.
 *
 * Used to verify that neither prototype performs a per-record durability sync:
 * the custom journal must show zero, SQLite must show only any one-time
 * setup sync. Build:
 *
 *   gcc -shared -fPIC -O2 -o /tmp/sync-count.so tools/sync-count.c -ldl
 *   LD_PRELOAD=/tmp/sync-count.so ./target/release/bench ...
 *
 * The counter is printed at process exit as SYNC_COUNT=<n>. It counts calls,
 * not bytes, and does not distinguish a data sync from a metadata sync.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

static int (*real_fsync)(int);
static int (*real_fdatasync)(int);
static unsigned long fsync_calls;
static unsigned long fdatasync_calls;

int fsync(int fd) {
    if (!real_fsync) {
        real_fsync = dlsym(RTLD_NEXT, "fsync");
    }
    fsync_calls++;
    return real_fsync(fd);
}

int fdatasync(int fd) {
    if (!real_fdatasync) {
        real_fdatasync = dlsym(RTLD_NEXT, "fdatasync");
    }
    fdatasync_calls++;
    return real_fdatasync(fd);
}

__attribute__((destructor)) static void report(void) {
    fprintf(stderr, "SYNC_COUNT fsync=%lu fdatasync=%lu total=%lu\n",
            fsync_calls, fdatasync_calls, fsync_calls + fdatasync_calls);
}
