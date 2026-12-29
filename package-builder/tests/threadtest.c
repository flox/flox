/*
 * threadtest.c — thread-safety regression test for the Flox "virtual sandbox".
 *
 * WHY THIS EXISTS
 * ---------------
 * The sandbox shared library (libsandbox.so on Linux, libsandbox.dylib on
 * macOS) is loaded into *every* process spawned during a manifest build via
 * LD_PRELOAD / DYLD_INSERT_LIBRARIES. Real build tools are heavily threaded
 * (linkers, compilers, `make -j`, language runtimes), so the interception
 * code runs concurrently from many threads at once. Several pieces of state
 * in closure.c / sandbox.c are held in *shared, mutable, file-scope* buffers
 * (e.g. `realpath_buf`, `pkgbuf`, `real_path`) and guarded by a mutex that is
 * never initialized. On Linux a zero-initialized mutex happens to be a valid
 * `PTHREAD_MUTEX_INITIALIZER`, so the bug stays hidden; on macOS the same
 * mutex is invalid and locking silently becomes a no-op. Either way the shared
 * buffers are a data race waiting to corrupt an answer.
 *
 * HOW IT DETECTS THE BUG WITHOUT A SANITIZER
 * ------------------------------------------
 * ThreadSanitizer would be the obvious tool, but its runtime does not work
 * with the Nix-provided clang on this machine. Instead we use a *behavioral
 * oracle*: we call `in_closure()` — whose return value is fully determined by
 * its argument — from many threads, where each thread always passes the *same*
 * path and therefore always expects the *same* answer:
 *
 *   - "IN" threads check a path that lives inside the recorded closure and so
 *     must always return `true`.
 *   - "OUT" threads check a path that is *not* in the closure and so must
 *     always return `false`.
 *
 * If the implementation were thread-safe, no thread could ever observe an
 * answer meant for a different path. But because `realpath()` writes into a
 * shared `realpath_buf` and the hash lookup reads from a shared `pkgbuf`, an
 * IN thread can have its buffer clobbered by a concurrent OUT thread (and vice
 * versa) in the window between "write the resolved path" and "look it up".
 * When that happens the thread observes the *wrong* answer, which we count as
 * a mismatch. Any mismatch at all is a positive reproduction of the race.
 *
 * This makes the failure deterministic in spirit (it reliably reproduces with
 * enough threads/iterations) and, unlike a sanitizer report, it runs anywhere.
 *
 * EXIT STATUS
 * -----------
 *   0  -> no mismatches observed: the code under test behaved as if race-free.
 *   1  -> at least one mismatch: a data race corrupted an answer (bug present).
 *   2  -> test could not be set up (e.g. could not find two usable store
 *         paths, or could not write the fixture). This is a test-harness
 *         problem, not a verdict about the sandbox.
 */

#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <limits.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

/* in_closure() is the public function under test; it is the shared core of
 * both the Linux and macOS sandbox libraries. We also forward-declare the
 * internal hash-table helpers linked from closure.c so we can unit-test exact
 * prefix collisions, @@out@@, and dynamic growth without widening closure.h. */
#include "../closure.h"

typedef struct hash_table hash_table_t;
hash_table_t *hash_table_init(size_t capacity);
int hash_table_store(hash_table_t *table, const char *key);
bool hash_table_lookup(hash_table_t *table, const char *key);
void hash_table_free(hash_table_t *table);

/* Tunables. The defaults are deliberately aggressive: realpath() does a lstat
 * per path component, which keeps the race window wide, and tens of thousands
 * of iterations across many threads makes an existing race overwhelmingly
 * likely to be observed at least once. Both can be overridden from the
 * environment so the same binary can be used for a quick smoke test or a long
 * soak test. */
#define DEFAULT_NTHREADS 16
#define DEFAULT_NITERS 20000

/* Number of synthetic requisites added alongside real store paths so the
 * end-to-end in_closure() fixture exercises dynamic growth past the old 4096
 * entry limit before loading late_requisite_in, @@out@@, and
 * FLOX_MANIFEST_BUILD_OUT. */
#define LARGE_CLOSURE_SYNTHETIC_COUNT 4105

/* The /nix/store directory entries we sample to build the test fixture. A
 * valid store path name is a 32-character base-32 hash, a dash, then a
 * human-readable name, so the shortest possible name is > 44 characters. */
#define MIN_STORE_NAME_LEN 45
#define NIX_STORE_DIR "/nix/store"

/* Shared, read-only-after-setup probe paths. They are assigned once in main()
 * before any worker thread starts, so reading them concurrently is safe.
 *
 * We collect directory-backed store objects (probed via a concrete child
 * file), a late store directory written after >4,100 synthetic requisites,
 * bare single-file /nix/store/... entries, and a bare FLOX_MANIFEST_BUILD_OUT
 * path. */
static char
    requisite_in[PATH_MAX]; /* store-object root listed early in requisites */
static char path_in[PATH_MAX];  /* child inside requisite_in -> expect true */
static char path_out[PATH_MAX]; /* child inside an *unlisted* store object */
static char
    late_requisite_in[PATH_MAX];    /* store-object listed after >4,100 lines */
static char late_path_in[PATH_MAX]; /* child inside late_requisite_in */
static char
    single_file_in[PATH_MAX]; /* bare regular /nix/store file in closure */
static char
    single_file_out[PATH_MAX];      /* bare regular /nix/store file unlisted */
static char build_out_in[PATH_MAX]; /* bare FLOX_MANIFEST_BUILD_OUT -> true */

static bool have_late_probe = false;
static bool have_single_file_probes = false;
static bool have_store_build_out = false;

#define MAX_PROBES 8
static const char *in_probes[MAX_PROBES];
static size_t num_in_probes = 0;
static const char *out_probes[MAX_PROBES];
static size_t num_out_probes = 0;

/* Outcome counters. Updated from every worker thread, hence atomic. */
static atomic_long total_checks = 0; /* how many in_closure() calls we made   */
static atomic_long mismatches = 0; /* how many returned the wrong answer     */

/* Worker that repeatedly asserts in-closure paths are reported as in-closure.
 * A `false` result here can only happen if a bug or data race corrupted an
 * answer, so we count it as a mismatch. */
static void *worker_in(void *arg) {
  long iters = *(long *)arg;
  for (long i = 0; i < iters; i++) {
    const char *probe = in_probes[(size_t)i % num_in_probes];
    bool result = in_closure(probe);
    atomic_fetch_add_explicit(&total_checks, 1, memory_order_relaxed);
    if (!result) {
      atomic_fetch_add_explicit(&mismatches, 1, memory_order_relaxed);
    }
  }
  return NULL;
}

/* Mirror of worker_in for paths that must never be considered in-closure. */
static void *worker_out(void *arg) {
  long iters = *(long *)arg;
  for (long i = 0; i < iters; i++) {
    const char *probe = out_probes[(size_t)i % num_out_probes];
    bool result = in_closure(probe);
    atomic_fetch_add_explicit(&total_checks, 1, memory_order_relaxed);
    if (result) {
      atomic_fetch_add_explicit(&mismatches, 1, memory_order_relaxed);
    }
  }
  return NULL;
}

/* Read a positive long from the environment, falling back to `dflt` when the
 * variable is unset or not parseable. Keeps the tunables in one place. */
static long env_long(const char *name, long dflt) {
  const char *value = getenv(name);
  if (value == NULL || *value == '\0') {
    return dflt;
  }
  char *end = NULL;
  long parsed = strtol(value, &end, 10);
  if (end == value || parsed <= 0) {
    return dflt;
  }
  return parsed;
}

/*
 * Given a candidate store-object directory, find any concrete child entry
 * inside it and write the resolved "<root>/<child>" path into `probe_out`
 * (size PATH_MAX). Returns 0 on success, -1 if the candidate is not a usable
 * directory or has no children we can resolve.
 *
 * Resolving through realpath() matters: it both proves the path exists (so the
 * answer is unambiguous — in_closure() treats non-existent paths as allowed)
 * and matches the value in_closure() computes internally.
 */
static int resolve_child_in(const char *root, char *probe_out) {
  DIR *dir = opendir(root);
  if (dir == NULL) {
    return -1; /* not a directory, or unreadable */
  }
  int ok = -1;
  struct dirent *entry;
  while ((entry = readdir(dir)) != NULL) {
    if (strcmp(entry->d_name, ".") == 0 || strcmp(entry->d_name, "..") == 0) {
      continue;
    }
    char child[PATH_MAX];
    int written = snprintf(child, sizeof(child), "%s/%s", root, entry->d_name);
    if (written < 0 || (size_t)written >= sizeof(child)) {
      continue;
    }
    if (realpath(child, probe_out) != NULL) {
      ok = 0;
      break;
    }
  }
  closedir(dir);
  return ok;
}

/*
 * Populate the probe paths from distinct /nix/store objects:
 *   - two/three store directories (with a resolvable child inside each)
 *   - up to three bare top-level regular files in /nix/store
 * Returns 0 on success, -1 if two usable store directories could not be found.
 */
static int pick_probe_paths(void) {
  DIR *dir = opendir(NIX_STORE_DIR);
  if (dir == NULL) {
    fprintf(stderr, "threadtest: cannot open %s: %s\n", NIX_STORE_DIR,
            strerror(errno));
    return -1;
  }

  bool have_in = false;
  bool have_out = false;
  bool have_single_in = false;
  bool have_single_out = false;
  struct dirent *entry;
  while (!(have_in && have_out && have_late_probe && have_single_in &&
           have_single_out && have_store_build_out) &&
         (entry = readdir(dir)) != NULL) {
    /* Skip "." / ".." and names shorter than a valid store object. */
    if (strlen(entry->d_name) < MIN_STORE_NAME_LEN) {
      continue;
    }

    char root[PATH_MAX];
    int written =
        snprintf(root, sizeof(root), "%s/%s", NIX_STORE_DIR, entry->d_name);
    if (written < 0 || (size_t)written >= sizeof(root)) {
      continue;
    }

    struct stat st;
    if (lstat(root, &st) != 0) {
      continue;
    }

    if (S_ISREG(st.st_mode)) {
      char resolved[PATH_MAX];
      if (realpath(root, resolved) == NULL ||
          strncmp(resolved, "/nix/store/", 11) != 0 || strlen(resolved) <= 44 ||
          strchr(resolved + 44, '/') != NULL) {
        continue;
      }
      if (!have_single_in) {
        snprintf(single_file_in, sizeof(single_file_in), "%s", resolved);
        have_single_in = true;
      } else if (!have_single_out && strcmp(resolved, single_file_in) != 0) {
        snprintf(single_file_out, sizeof(single_file_out), "%s", resolved);
        have_single_out = true;
      } else if (!have_store_build_out &&
                 strcmp(resolved, single_file_in) != 0 &&
                 strcmp(resolved, single_file_out) != 0) {
        snprintf(build_out_in, sizeof(build_out_in), "%s", resolved);
        have_store_build_out = true;
      }
      continue;
    }

    if (!S_ISDIR(st.st_mode)) {
      continue;
    }

    /* Directory with at least one resolvable child. */
    char probe[PATH_MAX];
    if (resolve_child_in(root, probe) != 0) {
      continue;
    }

    if (!have_in) {
      snprintf(requisite_in, sizeof(requisite_in), "%s", root);
      snprintf(path_in, sizeof(path_in), "%s", probe);
      have_in = true;
    } else if (!have_out) {
      snprintf(path_out, sizeof(path_out), "%s", probe);
      have_out = true;
    } else if (!have_late_probe) {
      snprintf(late_requisite_in, sizeof(late_requisite_in), "%s", root);
      snprintf(late_path_in, sizeof(late_path_in), "%s", probe);
      have_late_probe = true;
    }
  }
  closedir(dir);

  if (!(have_in && have_out)) {
    fprintf(
        stderr,
        "threadtest: could not find two usable store directories under %s\n",
        NIX_STORE_DIR);
    return -1;
  }

  have_single_file_probes = (have_single_in && have_single_out);
  return 0;
}

/* Paths of the temp fixture directory and optional fallback file to remove at
 * exit. Set once created, so cleanup happens on every exit path. */
static char fixture_to_clean[PATH_MAX];
static char build_out_file_to_clean[PATH_MAX];

/* atexit handler: remove the fixture files and directory. */
static void cleanup_fixture(void) {
  if (build_out_file_to_clean[0] != '\0') {
    unlink(build_out_file_to_clean);
  }
  if (fixture_to_clean[0] == '\0') {
    return;
  }
  char requisites_path[PATH_MAX];
  if (snprintf(requisites_path, sizeof(requisites_path), "%s/requisites.txt",
               fixture_to_clean) > 0) {
    unlink(requisites_path);
  }
  rmdir(fixture_to_clean);
}

/*
 * Build the $FLOX_ENV fixture in-place: a temp directory containing a
 * requisites.txt with >4,100 entries (requisite_in, bare single_file_in,
 * synthetic padding entries, and late_requisite_in at the tail) and
 * FLOX_MANIFEST_BUILD_OUT pointing to a real bare path outside requisites.txt.
 * On success, points FLOX_ENV and FLOX_MANIFEST_BUILD_OUT at the fixture.
 */
static int write_fixture(char *env_dir, size_t env_dir_size) {
  /* mkdtemp wants a writable template buffer ending in XXXXXX. */
  if (snprintf(env_dir, env_dir_size, "/tmp/flox-sandbox-threadtest-XXXXXX") <
      0) {
    return -1;
  }
  if (mkdtemp(env_dir) == NULL) {
    fprintf(stderr, "threadtest: mkdtemp failed: %s\n", strerror(errno));
    return -1;
  }
  /* Register cleanup now that the directory exists, so it is removed even if a
   * subsequent setup step fails and main() returns early. */
  snprintf(fixture_to_clean, sizeof(fixture_to_clean), "%s", env_dir);
  atexit(cleanup_fixture);

  if (!have_store_build_out) {
    char tmp_out[PATH_MAX];
    int written = snprintf(tmp_out, sizeof(tmp_out),
                           "%s/manifest-build-out-0123456789abcdef", env_dir);
    if (written < 0 || (size_t)written >= sizeof(tmp_out)) {
      return -1;
    }
    FILE *out_f = fopen(tmp_out, "w");
    if (out_f == NULL) {
      fprintf(stderr, "threadtest: cannot create %s: %s\n", tmp_out,
              strerror(errno));
      return -1;
    }
    fclose(out_f);
    snprintf(build_out_file_to_clean, sizeof(build_out_file_to_clean), "%s",
             tmp_out);
    if (realpath(tmp_out, build_out_in) == NULL) {
      snprintf(build_out_in, sizeof(build_out_in), "%s", tmp_out);
    }
  }

  char requisites_path[PATH_MAX];
  if (snprintf(requisites_path, sizeof(requisites_path), "%s/requisites.txt",
               env_dir) < 0) {
    return -1;
  }

  FILE *file = fopen(requisites_path, "w");
  if (file == NULL) {
    fprintf(stderr, "threadtest: cannot write %s: %s\n", requisites_path,
            strerror(errno));
    return -1;
  }

  fprintf(file, "%s\n", requisite_in);
  if (have_single_file_probes) {
    fprintf(file, "%s\n", single_file_in);
  }
  for (int i = 0; i < LARGE_CLOSURE_SYNTHETIC_COUNT; i++) {
    fprintf(file,
            "/nix/store/000000000000000000000000%08d-synthetic-req-%04d\n", i,
            i);
  }
  if (have_late_probe) {
    /* Also include a trailing slash to exercise normalization at >4,100. */
    fprintf(file, "%s/\n", late_requisite_in);
  }
  fclose(file);

  /* in_closure() reads FLOX_ENV and FLOX_MANIFEST_BUILD_OUT exactly once, so
   * both must be set before the first in_closure() call. */
  if (setenv("FLOX_ENV", env_dir, 1) != 0) {
    return -1;
  }
  if (setenv("FLOX_MANIFEST_BUILD_OUT", build_out_in, 1) != 0) {
    return -1;
  }
  return 0;
}

/* Direct regression checks against hash_table_init/store/lookup covering
 * exact prefix collisions, sub-44-character boundaries, bare single-file
 * store objects, @@out@@, FLOX_MANIFEST_BUILD_OUT, and dynamic resizing past
 * 4,100 entries. Returns 0 on success, 1 on failure. */
static int run_hash_table_unit_tests(void) {
  hash_table_t *prefix_tbl = hash_table_init(8);
  if (prefix_tbl == NULL) {
    fprintf(stderr, "threadtest: FAIL — hash_table_init(8) returned NULL\n");
    return 1;
  }

  const char *req_foo = "/nix/store/11111111111111111111111111111111-foo";
  const char *req_bar_extra =
      "/nix/store/22222222222222222222222222222222-bar-extra";
  if (hash_table_store(prefix_tbl, req_foo) != 0 ||
      hash_table_store(prefix_tbl, req_bar_extra) != 0) {
    fprintf(stderr, "threadtest: FAIL — hash_table_store failed\n");
    hash_table_free(prefix_tbl);
    return 1;
  }

  struct {
    const char *key;
    bool expected;
    const char *label;
  } prefix_cases[] = {
      {req_foo, true, "bare requisite -foo"},
      {"/nix/store/11111111111111111111111111111111-foo/bin/app", true,
       "child of -foo"},
      {"/nix/store/11111111111111111111111111111111-foo-extra", false,
       "bare -foo-extra must not match -foo"},
      {"/nix/store/11111111111111111111111111111111-foo-extra/bin/app", false,
       "child of -foo-extra must not match -foo"},
      {"/nix/store/11111111111111111111111111111111-fo", false,
       "shorter -fo must not match -foo"},
      {"/nix/store/22222222222222222222222222222222-bar", false,
       "bare -bar must not match -bar-extra"},
      {"/nix/store/22222222222222222222222222222222-bar/bin/app", false,
       "child of -bar must not match -bar-extra"},
      {req_bar_extra, true, "bare requisite -bar-extra"},
      {"", false, "empty key"},
      {"/nix/store", false, "bare /nix/store"},
      {"/nix/store/", false, "bare /nix/store/"},
      {"/nix/store/11111111111111111111111111111111-", false,
       "44-char store prefix with empty name"},
      {"/nix/store/11111111111111111111111111111111-/bin/app", false,
       "empty store-object name with child path"},
  };

  for (size_t i = 0; i < sizeof(prefix_cases) / sizeof(prefix_cases[0]); i++) {
    bool got = hash_table_lookup(prefix_tbl, prefix_cases[i].key);
    if (got != prefix_cases[i].expected) {
      fprintf(stderr,
              "threadtest: FAIL — prefix case '%s' (%s): expected %s, got %s\n",
              prefix_cases[i].label, prefix_cases[i].key,
              prefix_cases[i].expected ? "true" : "false",
              got ? "true" : "false");
      hash_table_free(prefix_tbl);
      return 1;
    }
  }
  hash_table_free(prefix_tbl);

  /* Force repeated growth from a tiny initial capacity past >4,100 requisites
   * plus @@out@@ plus a bare FLOX_MANIFEST_BUILD_OUT path. */
  hash_table_t *big_tbl = hash_table_init(4);
  if (big_tbl == NULL) {
    fprintf(stderr, "threadtest: FAIL — hash_table_init(4) returned NULL\n");
    return 1;
  }

  const int total_reqs = 4150;
  char key_buf[PATH_MAX];
  for (int i = 0; i < total_reqs; i++) {
    snprintf(key_buf, sizeof(key_buf),
             "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaa%08d-pkg-%04d", i, i);
    if (hash_table_store(big_tbl, key_buf) != 0) {
      fprintf(stderr, "threadtest: FAIL — hash_table_store dropped entry %d\n",
              i);
      hash_table_free(big_tbl);
      return 1;
    }
  }
  const char *sentinel = "@@out@@";
  const char *build_out =
      "/nix/store/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-manifest-build-out";
  const char *non_store_out = "/tmp/custom-manifest-build-out";
  if (hash_table_store(big_tbl, sentinel) != 0 ||
      hash_table_store(big_tbl, sentinel) != 0 ||
      hash_table_store(big_tbl, build_out) != 0 ||
      hash_table_store(big_tbl, non_store_out) != 0) {
    fprintf(stderr,
            "threadtest: FAIL — failed to store @@out@@ or build_out after "
            "%d entries\n",
            total_reqs);
    hash_table_free(big_tbl);
    return 1;
  }

  for (int i = 0; i < total_reqs; i++) {
    snprintf(key_buf, sizeof(key_buf),
             "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaa%08d-pkg-%04d", i, i);
    if (!hash_table_lookup(big_tbl, key_buf)) {
      fprintf(stderr,
              "threadtest: FAIL — missing bare requisite %d after resize\n", i);
      hash_table_free(big_tbl);
      return 1;
    }
    snprintf(key_buf, sizeof(key_buf),
             "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaa%08d-pkg-%04d/bin/tool", i, i);
    if (!hash_table_lookup(big_tbl, key_buf)) {
      fprintf(stderr,
              "threadtest: FAIL — missing child requisite %d after resize\n",
              i);
      hash_table_free(big_tbl);
      return 1;
    }
  }

  if (!hash_table_lookup(big_tbl, sentinel)) {
    fprintf(stderr,
            "threadtest: FAIL — @@out@@ not found after >4,100 loads\n");
    hash_table_free(big_tbl);
    return 1;
  }
  if (!hash_table_lookup(big_tbl, build_out) ||
      !hash_table_lookup(
          big_tbl,
          "/nix/store/"
          "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-manifest-build-out/bin/app")) {
    fprintf(stderr,
            "threadtest: FAIL — FLOX_MANIFEST_BUILD_OUT not found after "
            ">4,100 loads\n");
    hash_table_free(big_tbl);
    return 1;
  }
  if (!hash_table_lookup(big_tbl, non_store_out) ||
      hash_table_lookup(big_tbl, "/tmp/custom-manifest-build-out-extra")) {
    fprintf(stderr,
            "threadtest: FAIL — non-store FLOX_MANIFEST_BUILD_OUT check "
            "failed\n");
    hash_table_free(big_tbl);
    return 1;
  }
  if (hash_table_lookup(
          big_tbl,
          "/nix/store/"
          "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-manifest-build-out-extra")) {
    fprintf(
        stderr,
        "threadtest: FAIL — -extra falsely matched FLOX_MANIFEST_BUILD_OUT\n");
    hash_table_free(big_tbl);
    return 1;
  }
  if (hash_table_lookup(NULL, sentinel) || hash_table_lookup(big_tbl, NULL)) {
    fprintf(stderr, "threadtest: FAIL — NULL argument must return false\n");
    hash_table_free(big_tbl);
    return 1;
  }

  hash_table_free(big_tbl);
  return 0;
}

int main(void) {
  if (run_hash_table_unit_tests() != 0) {
    return 1;
  }

  long nthreads = env_long("THREADTEST_NTHREADS", DEFAULT_NTHREADS);
  long niters = env_long("THREADTEST_NITERS", DEFAULT_NITERS);

  /* Stage 1: choose real store paths and build a >4,100-entry fixture. */
  if (pick_probe_paths() != 0) {
    return 2;
  }
  char env_dir[PATH_MAX];
  if (write_fixture(env_dir, sizeof(env_dir)) != 0) {
    return 2;
  }

  in_probes[num_in_probes++] = path_in;
  if (have_late_probe) {
    in_probes[num_in_probes++] = late_path_in;
  }
  if (have_single_file_probes) {
    in_probes[num_in_probes++] = single_file_in;
  }
  in_probes[num_in_probes++] = build_out_in;

  out_probes[num_out_probes++] = path_out;
  if (have_single_file_probes) {
    out_probes[num_out_probes++] = single_file_out;
  }

  fprintf(stderr, "threadtest: FLOX_ENV=%s\n", env_dir);
  fprintf(stderr, "threadtest: in-closure  probe = %s\n", path_in);
  fprintf(stderr, "threadtest: out-closure probe = %s\n", path_out);
  if (have_late_probe) {
    fprintf(stderr, "threadtest: >4100th     probe = %s\n", late_path_in);
  }
  if (have_single_file_probes) {
    fprintf(stderr, "threadtest: single-file in    = %s\n", single_file_in);
    fprintf(stderr, "threadtest: single-file out   = %s\n", single_file_out);
  }
  fprintf(stderr, "threadtest: build-out   probe = %s\n", build_out_in);
  fprintf(stderr, "threadtest: %ld threads x %ld iters\n", nthreads, niters);

  /* Pre-warm the closure table on the main thread and verify every regression
   * probe single-threaded before launching the concurrent storm. */
  if (!in_closure(path_in)) {
    fprintf(stderr,
            "threadtest: setup error: in-closure probe not reported in closure"
            " (single-threaded). Fixture is wrong, aborting.\n");
    return 2;
  }
  if (in_closure(path_out)) {
    fprintf(stderr,
            "threadtest: setup error: out-closure probe reported in closure"
            " (single-threaded). Fixture is wrong, aborting.\n");
    return 2;
  }
  if (have_late_probe && !in_closure(late_path_in)) {
    fprintf(
        stderr,
        "threadtest: FAIL — >4,100th requisite was dropped from closure.\n");
    return 1;
  }
  if (have_single_file_probes && !in_closure(single_file_in)) {
    fprintf(stderr,
            "threadtest: FAIL — bare single-file store requisite rejected.\n");
    return 1;
  }
  if (have_single_file_probes && in_closure(single_file_out)) {
    fprintf(stderr, "threadtest: FAIL — unlisted bare single-file store path "
                    "accepted.\n");
    return 1;
  }
  if (!in_closure(build_out_in)) {
    fprintf(stderr,
            "threadtest: FAIL — bare FLOX_MANIFEST_BUILD_OUT rejected.\n");
    return 1;
  }

  /* Stage 2: launch the storm across all positive and negative probes. */
  pthread_t *threads = calloc((size_t)nthreads, sizeof(pthread_t));
  if (threads == NULL) {
    fprintf(stderr, "threadtest: out of memory\n");
    return 2;
  }
  for (long i = 0; i < nthreads; i++) {
    void *(*fn)(void *) = (i % 2 == 0) ? worker_in : worker_out;
    if (pthread_create(&threads[i], NULL, fn, &niters) != 0) {
      fprintf(stderr, "threadtest: pthread_create failed at %ld\n", i);
      return 2;
    }
  }
  for (long i = 0; i < nthreads; i++) {
    pthread_join(threads[i], NULL);
  }
  free(threads);

  /* Stage 3: verdict. */
  long checks = atomic_load(&total_checks);
  long bad = atomic_load(&mismatches);
  fprintf(stderr, "threadtest: %ld checks, %ld mismatches\n", checks, bad);
  if (bad != 0) {
    fprintf(stderr,
            "threadtest: FAIL — %ld/%ld in_closure() results were corrupted by"
            " a concurrent call (data race reproduced).\n",
            bad, checks);
    return 1;
  }
  fprintf(stderr, "threadtest: PASS — all results were correct under"
                  " concurrency.\n");
  return 0;
}
