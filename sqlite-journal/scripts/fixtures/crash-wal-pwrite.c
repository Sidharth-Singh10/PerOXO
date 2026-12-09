/*
 * crash-wal-pwrite.c - evaluation-only WAL commit-frame crash seam.
 *
 * SCOPE
 *   This is not production code. It is an unprivileged LD_PRELOAD interposer
 *   for an isolated synthetic child process. It never sends signals and never
 *   opens a path. Its only writes are the caller's pwrite64 and the explicit
 *   marker fd. It only:
 *     1. passes the caller's pwrite64 through to the real implementation;
 *     2. records the real 24-byte WAL frame-header write when that header has
 *        a non-zero commit marker;
 *     3. at entry to the immediately following page-data pwrite64 - before
 *        that page write is issued - writes one fixed marker to an explicitly
 *        inherited fd and parks.
 *
 *   The parent/controller is responsible for SIGKILL. While parked, the WAL
 *   contains the 24-byte commit frame header and the page-data write has not
 *   been submitted. If the controller disappears, or the park timeout expires,
 *   the child exits with CRASH_SEAM_EXIT_CODE (86), not with SIGKILL.
 *
 * STATIC CONFIRMATION FOR THE PINNED BINARY (no build/run)
 *   target/release/crash_oracle:
 *     readelf -Ws  -> UND pwrite64@GLIBC_2.2.5
 *     nm           -> unixWrite at 0x13e450; aSyscall at 0x301200
 *     objdump      -> unixWrite calls *0x128(%r14), r14 = &aSyscall
 *     readelf -rW  -> relocation at 0x301328 (aSyscall+0x128) is pwrite64
 *   libsqlite3-sys 0.39.1 / SQLite 3.54.1:
 *     walWriteOneFrame() calls sqlite3OsWrite() once for the 24-byte header
 *     (WAL_FRAME_HDRSIZE) and once for the page data. unixWrite() reaches
 *     pwrite64. Frame layout:
 *       header offset = 32 + (iFrame-1) * (page_size + 24)
 *       header[0..3]  = page number, big-endian
 *       header[4..7]  = db size in pages (commit marker; non-zero = commit)
 *       header[8..15] = salts
 *       header[16..23]= frame checksum
 *   This is static evidence only. Runtime interposition is intentionally
 *   unverified until the sustained slot frees; this fixture was not built or
 *   run while writing it.
 *
 * REQUIRED ENVIRONMENT (only in the synthetic child)
 *   SQLITE_WAL_CRASH_ENABLE=1             explicit opt-in
 *   SQLITE_WAL_CRASH_PATH=<abs path>      exact resolved absolute .db-wal
 *                                         path, as /proc/self/fd reports it
 *   SQLITE_WAL_CRASH_FD=<n>               inherited marker fd (>=3); a pipe
 *                                         write end is recommended
 *   SQLITE_WAL_CRASH_TIMEOUT_MS=<ms>      optional; default 5000, max 60000
 *
 * MARKER (one line, written with a raw write loop to SQLITE_WAL_CRASH_FD)
 *   CRASH_SEAM_WAL_HEADER_PARKED offset=<decimal> wrote=24\n
 *   offset is the target frame-header offset, not the page-data offset.
 *
 * PARENT INTEGRATION CONTRACT
 *   1. Create a pipe. Keep the read end in the controller and set FD_CLOEXEC on
 *      it so the child cannot keep the read end open. Clear FD_CLOEXEC on the
 *      write end (or dup2 it to a fixed fd) and pass its number as
 *      SQLITE_WAL_CRASH_FD. Close the controller's copy of the write end after
 *      spawn so pipe hang-up is meaningful.
 *   2. Spawn only the isolated synthetic SQLite child with LD_PRELOAD set to
 *      this library and the three required variables above. Never load this
 *      into a production process or point PATH at a protected database.
 *   3. Read one marker line with a bounded deadline. The marker is emitted
 *      only after the real 24-byte header pwrite64 returned exactly 24 bytes.
 *      A missing/malformed marker is "seam not hit", not a crash result.
 *   4. Only after a valid marker, send SIGKILL to that exact child and reap it.
 *      Verify WIFSIGNALED && WTERMSIG == SIGKILL. A child exit 86 means the
 *      controller disappeared or the timeout expired; do not record that as
 *      SIGNAL evidence.
 *   5. Verify the on-disk state independently. The seam guarantees only that
 *      the commit header was written and the page-data write was not issued;
 *      it does not guarantee a checksum-invalid frame if old page bytes at
 *      that offset happen to match the new page content. Recovery outcome is
 *      the oracle's evidence.
 *
 * FAILURE BEHAVIOUR
 *   Disabled/missing/invalid environment, non-target fd, non-24-byte write,
 *   zero commit marker, non-frame offset, WAL header unreadable/invalid,
 *   marker write failure, and short/failed header writes all fall through to
 *   the normal real pwrite64 immediately. No park and no extra write occurs.
 *   A park that loses the controller or exceeds the timeout self-terminates
 *   with exit code 86. No signal is sent by this library.
 *
 * BUILD (when the sustained slot is free)
 *   cc -O2 -fPIC -shared -Wall -Wextra \
 *      -o libcrash-wal-pwrite.so crash-wal-pwrite.c -ldl
 *
 * Linux/POSIX only. Single-writer SQLite WAL assumption. Bytes and timing are
 * never part of performance or production evidence.
 */

#define _GNU_SOURCE

#if !defined(__linux__)
#error "crash-wal-pwrite.c requires Linux (/proc/self/fd and SYS_pwrite64)."
#endif

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

#define CRASH_SEAM_EXIT_CODE 86
#define CRASH_SEAM_DEFAULT_TIMEOUT_MS 5000
#define WAL_HDRSIZE 32u
#define WAL_FRAME_HDRSIZE 24u
#define WAL_MAGIC 0x377f0682u

typedef uint32_t u32;
typedef uint64_t u64;
typedef ssize_t (*pwrite64_fn)(int, const void *, size_t, off64_t);

static int g_enabled;
static char g_wal_path[PATH_MAX];
static int g_marker_fd = -1;
static int g_timeout_ms = CRASH_SEAM_DEFAULT_TIMEOUT_MS;
static pwrite64_fn g_real_pwrite64;
static int g_parked;

/* The header and its page write happen in one writer thread. */
static __thread int t_pending;
static __thread int t_pending_fd;
static __thread off64_t t_pending_header_offset;
static __thread u32 t_pending_page_size;

static u32 seam_be32(const unsigned char *p) {
  return ((u32)p[0] << 24) | ((u32)p[1] << 16) | ((u32)p[2] << 8) | (u32)p[3];
}

static int seam_env_long(const char *name, long lo, long hi, long *out) {
  const char *s = getenv(name);
  char *end = NULL;
  long value;

  if (s == NULL || *s == '\0') return 0;
  errno = 0;
  value = strtol(s, &end, 10);
  if (errno != 0 || end == s || *end != '\0' || value < lo || value > hi) {
    return 0;
  }
  *out = value;
  return 1;
}

static ssize_t seam_real_pwrite64(int fd, const void *buf, size_t count,
                                  off64_t offset) {
  if (g_real_pwrite64 != NULL) return g_real_pwrite64(fd, buf, count, offset);
#if defined(SYS_pwrite64)
  return (ssize_t)syscall(SYS_pwrite64, fd, buf, count, offset);
#else
  errno = ENOSYS;
  return -1;
#endif
}

/* Exact path plus inode match. Read-only: readlink/fstat/stat only. */
static int seam_is_target_wal(int fd) {
  char proc[64];
  char link[PATH_MAX + 1];
  struct stat fd_stat;
  struct stat path_stat;
  int n;
  ssize_t r;

  if (fd == g_marker_fd) return 0;
  n = snprintf(proc, sizeof proc, "/proc/self/fd/%d", fd);
  if (n < 0 || (size_t)n >= sizeof proc) return 0;
  r = readlink(proc, link, sizeof link - 1);
  if (r <= 0 || (size_t)r >= sizeof link - 1) return 0;
  link[r] = '\0';
  if (strcmp(link, g_wal_path) != 0) return 0;

  if (fstat(fd, &fd_stat) != 0 || !S_ISREG(fd_stat.st_mode)) return 0;
  if (stat(g_wal_path, &path_stat) != 0) return 0;
  return fd_stat.st_dev == path_stat.st_dev &&
         fd_stat.st_ino == path_stat.st_ino;
}

/* Read page size from the WAL header; validate magic and power-of-two range. */
static int seam_wal_page_size(int fd, u32 *page_size_out) {
  unsigned char hdr[12];
  ssize_t n;
  u32 magic;
  u32 page_size;

#if defined(SYS_pread64)
  n = (ssize_t)syscall(SYS_pread64, fd, hdr, sizeof hdr, (off64_t)0);
#else
  n = pread(fd, hdr, sizeof hdr, 0);
#endif
  if (n != (ssize_t)sizeof hdr) return 0;

  magic = seam_be32(hdr);
  if (magic != WAL_MAGIC && magic != (WAL_MAGIC | 1u)) return 0;

  page_size = seam_be32(hdr + 8);
  if (page_size < 512u || page_size > 65536u) return 0;
  if ((page_size & (page_size - 1u)) != 0) return 0;

  *page_size_out = page_size;
  return 1;
}

static int seam_write_marker(const char *buf, size_t len) {
  size_t off = 0;

  while (off < len) {
    ssize_t w;
#if defined(SYS_write)
    w = (ssize_t)syscall(SYS_write, g_marker_fd, buf + off, len - off);
#else
    w = write(g_marker_fd, buf + off, len - off);
#endif
    if (w < 0) {
      if (errno == EINTR) continue;
      return 0;
    }
    if (w == 0) return 0;
    off += (size_t)w;
  }
  return 1;
}

static int seam_emit_marker(off64_t header_offset) {
  char line[160];
  int n = snprintf(line, sizeof line,
                   "CRASH_SEAM_WAL_HEADER_PARKED offset=%lld wrote=24\n",
                   (long long)header_offset);
  if (n < 0 || (size_t)n >= sizeof line) return 0;
  return seam_write_marker(line, (size_t)n);
}

/*
 * Park without signals. A closed marker pipe (POLLERR/POLLHUP/POLLNVAL)
 * or the bounded deadline terminates the child. Actual SIGKILL belongs to
 * the controller.
 */
static void seam_park(void) {
  struct timespec start;

  if (clock_gettime(CLOCK_MONOTONIC, &start) != 0) {
    _exit(CRASH_SEAM_EXIT_CODE);
  }

  for (;;) {
    struct pollfd pfd;
    struct timespec now;
    int64_t elapsed_ns;
    int r;

    /* Check the deadline before every wait, including EINTR retries. */
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
      _exit(CRASH_SEAM_EXIT_CODE);
    }
    elapsed_ns = (int64_t)(now.tv_sec - start.tv_sec) * 1000000000LL +
                 (int64_t)(now.tv_nsec - start.tv_nsec);
    if (elapsed_ns >= (int64_t)g_timeout_ms * 1000000LL) {
      _exit(CRASH_SEAM_EXIT_CODE);
    }

    pfd.fd = g_marker_fd;
    pfd.events = 0;
    pfd.revents = 0;
    r = poll(&pfd, 1, 50);
    if (r < 0) {
      if (errno == EINTR) continue;
      _exit(CRASH_SEAM_EXIT_CODE);
    }
    if (r > 0 && (pfd.revents & (POLLERR | POLLHUP | POLLNVAL)) != 0) {
      _exit(CRASH_SEAM_EXIT_CODE);
    }
    if (r > 0 && (pfd.revents & (POLLERR | POLLHUP | POLLNVAL)) == 0) {
      /* Not a pipe, or an unexpected readiness: avoid a tight loop. */
      struct timespec slice = {0, 50 * 1000 * 1000};
      (void)nanosleep(&slice, NULL);
    }
  }
}

/*
 * A 24-byte WAL frame header with a non-zero commit marker. Perform the real
 * write first, then remember the header offset. The park happens at entry to
 * the following page-data write, so the header pwrite has returned (kernel
 * page cache, not fsync) and the page bytes have not been submitted.
 */
static ssize_t seam_frame_header(int fd, const void *buf, size_t count,
                                 off64_t offset) {
  const unsigned char *hdr = (const unsigned char *)buf;
  u32 page_size;
  u64 frame_size;
  u64 rel;
  ssize_t rc;

  if (count != WAL_FRAME_HDRSIZE || buf == NULL) goto plain;
  if (offset < (off64_t)WAL_HDRSIZE) goto plain;
  if (seam_be32(hdr) == 0) goto plain;
  if (seam_be32(hdr + 4) == 0) goto plain; /* commit marker */
  if (!seam_wal_page_size(fd, &page_size)) goto plain;

  frame_size = (u64)page_size + WAL_FRAME_HDRSIZE;
  rel = (u64)offset - WAL_HDRSIZE;
  if (rel % frame_size != 0) goto plain;

  rc = seam_real_pwrite64(fd, buf, count, offset);
  if (rc == (ssize_t)count) {
    t_pending = 1;
    t_pending_fd = fd;
    t_pending_header_offset = offset;
    t_pending_page_size = page_size;
  }
  return rc;

plain:
  t_pending = 0;
  return seam_real_pwrite64(fd, buf, count, offset);
}

__attribute__((visibility("default")))
ssize_t pwrite64(int fd, const void *buf, size_t count, off64_t offset) {
  if (!g_enabled) return seam_real_pwrite64(fd, buf, count, offset);

  if (t_pending) {
    if (fd == t_pending_fd &&
        offset == t_pending_header_offset + (off64_t)WAL_FRAME_HDRSIZE &&
        count == (size_t)t_pending_page_size) {
      off64_t header_offset = t_pending_header_offset;
      t_pending = 0;
      if (!__atomic_exchange_n(&g_parked, 1, __ATOMIC_SEQ_CST)) {
        if (seam_emit_marker(header_offset)) seam_park();
      }
      /* Marker failure or a previous park: fall through to the page write. */
    } else {
      t_pending = 0;
    }
  }

  if (count == WAL_FRAME_HDRSIZE && buf != NULL) {
    const unsigned char *hdr = (const unsigned char *)buf;
    /* Cheap reject before the path/inode syscalls. */
    if (seam_be32(hdr) != 0 && seam_be32(hdr + 4) != 0 &&
        seam_is_target_wal(fd)) {
      return seam_frame_header(fd, buf, count, offset);
    }
  }

  return seam_real_pwrite64(fd, buf, count, offset);
}

__attribute__((constructor)) static void seam_init(void) {
  const char *enable = getenv("SQLITE_WAL_CRASH_ENABLE");
  const char *path = getenv("SQLITE_WAL_CRASH_PATH");
  long fd = -1;
  long timeout = CRASH_SEAM_DEFAULT_TIMEOUT_MS;
  size_t path_len;

  if (enable == NULL || strcmp(enable, "1") != 0) return;
  if (path == NULL || path[0] != '/') return;
  path_len = strlen(path);
  if (path_len == 0 || path_len >= sizeof g_wal_path) return;

  if (!seam_env_long("SQLITE_WAL_CRASH_FD", 3, (long)INT_MAX, &fd)) return;
  if (fcntl((int)fd, F_GETFD) < 0) return;
  if (!seam_env_long("SQLITE_WAL_CRASH_TIMEOUT_MS", 1, 60000, &timeout)) {
    timeout = CRASH_SEAM_DEFAULT_TIMEOUT_MS;
  }

  g_real_pwrite64 = (pwrite64_fn)dlsym(RTLD_NEXT, "pwrite64");
  (void)signal(SIGPIPE, SIG_IGN);

  memcpy(g_wal_path, path, path_len + 1);
  g_marker_fd = (int)fd;
  g_timeout_ms = (int)timeout;
  g_enabled = 1;
}
