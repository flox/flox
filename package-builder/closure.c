/*
 * The Flox "virtual sandbox" warns or aborts when encountering an ELF access
 * from outside the closure of packages implied by $FLOX_ENV. In this regard
 * it can provide the same guarantees at an ELF level provided by the sandbox
 * itself, but at an _advisory_ level, so that developers are informed of
 * missing dependencies without actually breaking anything.
 *
 * The virtual sandbox is enabled with `FLOX_VIRTUAL_SANDBOX=(warn|enforce)`
 * set in the environment, and we do this when wrapping files in the bin
 * directory in the course of performing a manifest build.
 *
 * As with the parsing of FLOX_ENV_DIRS, it is essential that this parsing
 * of the closure be performant and initialized only once per invocation, so we
 * start by reading closure paths into a btable from $FLOX_ENV/requisites.txt.
 */

#define _GNU_SOURCE
#include <limits.h>
#include <pthread.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// Declare version bindings to work with minimum supported GLIBC versions.
#ifdef linux
#include "glibc-bindings.h"
// closure.c calls fopen, calloc, and free, so their references must be bound
// to the minimum GLIBC version like the other symbols in glibc-bindings.h.
// Keeping fopen here (rather than in that shared header) avoids versioning
// sandbox.c's own fopen interceptor; keeping calloc/free here avoids
// modifying glibc-bindings.h outside this module.
__asm__(".symver fopen,fopen@" GLIBC_MIN_VERSION);
__asm__(".symver calloc,calloc@" GLIBC_MIN_VERSION);
__asm__(".symver free,free@" GLIBC_MIN_VERSION);
#endif

#define HASH_MULTIPLIER 31
#define INITIAL_CAPACITY 1024

#define NIX_STORE_PREFIX "/nix/store/"
#define NIX_STORE_PREFIX_LEN 11
// "/nix/store/" (11) + 32-char hash + "-" (1) = 44
#define NIX_STORE_OBJECT_PREFIX_LEN 44

typedef struct {
  char *key; // NULL when empty; heap-allocated NUL-terminated string otherwise
} hash_entry_t;

typedef struct hash_table {
  hash_entry_t *entries;
  size_t size;
  size_t capacity;
} hash_table_t;

hash_table_t *hash_table_init(size_t capacity);
int hash_table_store(hash_table_t *table, const char *key);
bool hash_table_lookup(hash_table_t *table, const char *key);
void hash_table_free(hash_table_t *table);

// Whether to emit verbose debug tracing, controlled by FLOX_DEBUG_CLOSURE.
// Written exactly once (under closure_table_once, below) and only read
// afterwards, so it needs no further synchronization.
static int debug_closure = 0;

// Emit a debug line when tracing is enabled.
//
// Wrapped in `do { ... } while (0)` so the macro is a single statement and is
// safe to use as the body of an `if`/`else` without surprising the surrounding
// control flow (the previous bare-`if` form silently swallowed adjacent
// `else` branches).
#define debug(format, ...)                                                     \
  do {                                                                         \
    if (debug_closure)                                                         \
      fprintf(stderr, "CLOSURE DEBUG[%d]: " format "\n", getpid(),             \
              __VA_ARGS__);                                                    \
  } while (0)

static size_t hash_n(const char *key, size_t len, size_t capacity) {
  size_t hash_value = 0;
  for (size_t i = 0; i < len; i++) {
    hash_value = hash_value * HASH_MULTIPLIER + (unsigned char)key[i];
  }
  return hash_value % capacity;
}

static bool key_equals_n(const char *entry, const char *key, size_t len) {
  return strncmp(entry, key, len) == 0 && entry[len] == '\0';
}

hash_table_t *hash_table_init(size_t capacity) {
  if (capacity == 0)
    capacity = INITIAL_CAPACITY;
  else if (capacity < 2)
    capacity = 2;

  if (capacity > SIZE_MAX / sizeof(hash_entry_t))
    return NULL;

  hash_table_t *table = calloc(1, sizeof(hash_table_t));
  if (table == NULL)
    return NULL;

  table->entries = calloc(capacity, sizeof(hash_entry_t));
  if (table->entries == NULL) {
    free(table);
    return NULL;
  }

  table->size = 0;
  table->capacity = capacity;
  return table;
}

void hash_table_free(hash_table_t *table) {
  if (table == NULL)
    return;
  if (table->entries != NULL) {
    for (size_t i = 0; i < table->capacity; i++) {
      free(table->entries[i].key);
    }
    free(table->entries);
  }
  free(table);
}

static size_t find_empty_slot(const hash_entry_t *entries, size_t capacity,
                              const char *key, size_t key_len) {
  size_t index = hash_n(key, key_len, capacity);
  while (entries[index].key != NULL) {
    index = (index + 1) % capacity;
  }
  return index;
}

static int hash_table_resize(hash_table_t *table) {
  if (table->capacity > SIZE_MAX / 2)
    return -1;
  size_t new_capacity = table->capacity * 2;
  if (new_capacity > SIZE_MAX / sizeof(hash_entry_t))
    return -1;

  hash_entry_t *new_entries = calloc(new_capacity, sizeof(hash_entry_t));
  if (new_entries == NULL)
    return -1;

  for (size_t i = 0; i < table->capacity; i++) {
    char *key = table->entries[i].key;
    if (key == NULL)
      continue;
    size_t index = find_empty_slot(new_entries, new_capacity, key, strlen(key));
    new_entries[index].key = key;
  }

  free(table->entries);
  table->entries = new_entries;
  table->capacity = new_capacity;
  return 0;
}

static int hash_table_store_n(hash_table_t *table, const char *key,
                              size_t key_len) {
  if (table == NULL || table->entries == NULL || table->capacity == 0 ||
      key == NULL || key_len >= (size_t)INT_MAX) {
    return -1;
  }

  size_t index = hash_n(key, key_len, table->capacity);
  for (size_t probed = 0;
       probed < table->capacity && table->entries[index].key != NULL;
       probed++) {
    if (key_equals_n(table->entries[index].key, key, key_len))
      return 0;
    index = (index + 1) % table->capacity;
  }

  // Keep load factor <= 50% so open-addressing probe chains stay short and
  // always terminate on an empty slot.
  if (table->size + 1 > table->capacity / 2) {
    if (hash_table_resize(table) != 0)
      return -1;
    index = find_empty_slot(table->entries, table->capacity, key, key_len);
  }

  char *copy = calloc(key_len + 1, 1);
  if (copy == NULL)
    return -1;
  snprintf(copy, key_len + 1, "%s", key);

  table->entries[index].key = copy;
  table->size++;
  return 0;
}

int hash_table_store(hash_table_t *table, const char *key) {
  if (key == NULL)
    return -1;
  return hash_table_store_n(table, key, strlen(key));
}

bool hash_table_lookup(hash_table_t *table, const char *key) {
  if (table == NULL || table->entries == NULL || table->capacity == 0 ||
      key == NULL || key[0] == '\0') {
    return false;
  }

  size_t key_len = strlen(key);
  size_t lookup_len;

  if (strncmp(key, NIX_STORE_PREFIX, NIX_STORE_PREFIX_LEN) == 0) {
    // We key on the Nix store-object prefix: "/nix/store/" + 32-char hash +
    // '-', which is exactly 44 characters, followed by a non-empty store-object
    // name. Anything <= 44 characters cannot name a store object, so reject it
    // up front (which also guards the `key + 44` pointer arithmetic below).
    //   /nix/store/12345678901234567890123456789012-foobar-1.2.3/bin/foo
    //   ^^^^^^^^^^ ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ ^
    //     (11)                 (32)               (1) = 44
    if (key_len <= NIX_STORE_OBJECT_PREFIX_LEN)
      return false;

    // Locate the first '/' after the store-object prefix. If present, the
    // substring up to it is the store-object root; if absent, `key` itself is
    // a bare store object (e.g. pkgs.writeText, fetchurl, or bare $out).
    const char *pkgend = strchr(key + NIX_STORE_OBJECT_PREFIX_LEN, '/');
    if (pkgend != NULL) {
      if (pkgend == key + NIX_STORE_OBJECT_PREFIX_LEN)
        return false;
      lookup_len = (size_t)(pkgend - key);
    } else {
      lookup_len = key_len;
    }
  } else {
    // Non-store entries (e.g. "@@out@@" or a non-store FLOX_MANIFEST_BUILD_OUT
    // in tests) require an exact entry match.
    lookup_len = key_len;
  }

  int print_len = lookup_len > (size_t)INT_MAX ? INT_MAX : (int)lookup_len;
  debug("hash_table_lookup(%s), looking for %.*s in hashtable", key, print_len,
        key);

  size_t index = hash_n(key, lookup_len, table->capacity);
  for (size_t probed = 0;
       probed < table->capacity && table->entries[index].key != NULL;
       probed++) {
    debug("comparing %s to %.*s", table->entries[index].key, print_len, key);
    if (key_equals_n(table->entries[index].key, key, lookup_len)) {
      debug("%s is in the closure", key);
      return true;
    }
    index = (index + 1) % table->capacity;
  }
  debug("%s is not in the closure", key);
  return false;
}

// The parsed closure table together with its one-time initializer.
//
// Building the table reads requisites.txt plus a couple of environment
// variables, and must happen exactly once even when the very first lookups
// arrive concurrently on several threads. We drive that with pthread_once():
// `closure_table` is published by the initializer and only read afterwards,
// and pthread_once() supplies the happens-before ordering, so the lookup path
// itself needs no locking. (The previous code did an unsynchronized
// check-then-build on a shared `static` pointer, so racing first calls could
// each parse the file into the same table.)
static pthread_once_t closure_table_once = PTHREAD_ONCE_INIT;
static hash_table_t *closure_table = NULL; // stays NULL if init fails

// Strip any trailing slash(es) so stored paths match the slash-free roots
// queried by hash_table_lookup(). Empty or slash-only inputs are ignored.
static int store_normalized_path(hash_table_t *table, const char *path) {
  if (path == NULL)
    return 0;

  size_t len = strlen(path);
  while (len > 0 && path[len - 1] == '/') {
    len--;
  }
  if (len == 0)
    return 0;

  return hash_table_store_n(table, path, len);
}

// One-time initializer, invoked via pthread_once() from in_closure().
//
// On any failure it leaves closure_table == NULL and prints a diagnostic;
// in_closure() then treats a NULL table as "nothing is in the closure", so a
// setup failure causes accesses to be flagged rather than silently allowed.
static void closure_table_init(void) {
  // Latch the debug flag once, here, while still effectively single-threaded.
  debug_closure = (getenv("FLOX_DEBUG_CLOSURE") != NULL);

  const char *env_path = getenv("FLOX_ENV");
  if (!env_path) {
    fprintf(stderr, "FLOX_ENV environment variable not set\n");
    return;
  }

  char requisites_path[PATH_MAX];
  int written = snprintf(requisites_path, sizeof(requisites_path),
                         "%s/requisites.txt", env_path);
  if (written < 0 || (size_t)written >= sizeof(requisites_path)) {
    fprintf(stderr, "Error: FLOX_ENV path exceeds PATH_MAX\n");
    return;
  }

  FILE *file = fopen(requisites_path, "r");
  if (!file) {
    perror("Error opening requisites.txt");
    return;
  }

  hash_table_t *table = hash_table_init(INITIAL_CAPACITY);
  if (table == NULL) {
    fprintf(stderr, "Error: Failed to allocate closure hash table\n");
    fclose(file);
    return;
  }

  char line[PATH_MAX + 2];
  while (fgets(line, sizeof(line), file)) {
    size_t raw_len = strlen(line);
    if (raw_len == sizeof(line) - 1 && line[raw_len - 1] != '\n') {
      char drain[PATH_MAX];
      if (fgets(drain, sizeof(drain), file) != NULL) {
        size_t dlen = strlen(drain);
        while (dlen > 0 && drain[dlen - 1] != '\n' &&
               fgets(drain, sizeof(drain), file) != NULL) {
          dlen = strlen(drain);
        }
        fprintf(stderr,
                "Error: Requisite path exceeds maximum length, skipping\n");
        continue;
      }
    }

    line[strcspn(line, "\r\n")] = '\0';
    if (store_normalized_path(table, line) != 0) {
      fprintf(stderr,
              "Error: Failed to store requisite path in closure table\n");
      fclose(file);
      hash_table_free(table);
      return;
    }
  }
  fclose(file);

  // Because this library is itself loaded via LD_PRELOAD /
  // DYLD_INSERT_LIBRARIES, bless a sentinel so we never flag our own output.
  if (hash_table_store(table, "@@out@@") != 0) {
    fprintf(stderr, "Error: Failed to store @@out@@ in closure table\n");
    hash_table_free(table);
    return;
  }

  // The manifest-built package's own output path is also blessed; it reaches
  // us via FLOX_MANIFEST_BUILD_OUT. Canonicalize it when possible so symlinked
  // prefixes match in_closure()'s realpath() lookups, falling back to the raw
  // path if it does not exist yet.
  const char *additional_path = getenv("FLOX_MANIFEST_BUILD_OUT");
  if (additional_path != NULL && additional_path[0] != '\0') {
    char resolved_additional[PATH_MAX];
    const char *to_store = additional_path;
    if (realpath(additional_path, resolved_additional) != NULL)
      to_store = resolved_additional;

    if (store_normalized_path(table, to_store) != 0) {
      fprintf(
          stderr,
          "Error: Failed to store FLOX_MANIFEST_BUILD_OUT in closure table\n");
      hash_table_free(table);
      return;
    }
  }

  debug("loaded %zu entries from requisites.txt", table->size);

  // Publish the fully built table last. Until this store completes, concurrent
  // callers observe NULL (via pthread_once ordering) and decline to match.
  closure_table = table;
}

bool in_closure(const char *path) {
  // Build the closure table exactly once, even under concurrent first calls.
  pthread_once(&closure_table_once, closure_table_init);
  if (closure_table == NULL)
    return false; // initialization failed and was already diagnosed

  // Resolve into a *local* (stack) buffer. This used to be a shared file-scope
  // `realpath_buf`, which meant two threads resolving different paths would
  // overwrite each other between this call and the hash lookup below — the
  // central data race this rewrite eliminates.
  char realpath_buf[PATH_MAX];
  if (realpath(path, realpath_buf) == NULL) {
    // Most likely the path does not exist. Allow it through so the real system
    // call can surface ENOENT itself rather than us masking it with EACCES.
    debug("%s not found, allowing sandbox access", path);
    return true;
  }

  return hash_table_lookup(closure_table, realpath_buf);
}
