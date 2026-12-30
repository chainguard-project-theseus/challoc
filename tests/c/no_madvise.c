/*
 * A kernel without madvise(2) (built without CONFIG_ADVISE_SYSCALLS):
 * every call answers ENOSYS. A seccomp filter gives that answer to the
 * whole process, installed before challoc initialises: the program installs
 * it and re-executes itself. Nothing may abort, freed memory stays dirty
 * (never assumed zero), guards fall back to PROT_NONE pages, and a purge
 * the kernel refuses for good is not retried at every tick. The driver in
 * src/api/c_programs.rs runs one mode per process:
 *
 *   mixed       (any conf)              small, large and huge blocks: free,
 *                                       malloc_trim(0), calloc of the reused
 *                                       memory is zero, realloc keeps the
 *                                       contents, threads, fork
 *   guard       (guards on)             a write past a huge run faults
 *   decay       dirty_decay_ms:100      the decay walks from the slow path:
 *                                       refused, and backed off
 *   background  background_thread:true, the same from the background thread
 *               dirty_decay_ms:100
 *
 * `failed_discards` of malloc_stats_print's `purge advice:` line counts
 * the refused ranges, so a run whose purges never reached the kernel fails
 * instead of passing.
 */
#include "common.h"

#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <stddef.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>

#if defined(__x86_64__)
#define NATIVE_ARCH AUDIT_ARCH_X86_64
#elif defined(__aarch64__)
#define NATIVE_ARCH AUDIT_ARCH_AARCH64
#else
#error "no seccomp arch for this target"
#endif

/* Set in the environment of the re-executed program, under the filter. */
#define FILTERED "NO_MADVISE_FILTERED"

static void refuse_madvise(char **argv)
{
    struct sock_filter prog[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, arch)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, NATIVE_ARCH, 0, 3),
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_madvise, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | ENOSYS),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog fp = { .len = sizeof prog / sizeof prog[0], .filter = prog };
    REQUIRE(setenv(FILTERED, "1", 1) == 0, "setenv: %s", strerror(errno));
    REQUIRE(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0, "PR_SET_NO_NEW_PRIVS: %s", strerror(errno));
    REQUIRE(prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &fp) == 0, "PR_SET_SECCOMP: %s", strerror(errno));
    execv("/proc/self/exe", argv);
    REQUIRE(0, "execv: %s", strerror(errno));
}

/* The report's `failed_discards N` (ranges whose discard failed so far). */
static long failed_discards(void)
{
    static char report[1 << 18];
    stats_report(malloc_stats_print, NULL, report, sizeof report);
    const char *f = strstr(report, "failed_discards ");
    REQUIRE(f != NULL, "no failed_discards in the report");
    return strtol(f + strlen("failed_discards "), NULL, 10);
}

/* A small class, one of several pages, a run under and one over the 16 KiB
 * from which a reused purged extent would be discarded again instead of
 * cleared, and one over `huge_retain_max` (64 MiB), purged as it is freed. */
static const size_t sizes[] = { 64, 2048, 40000, 300 << 10, 1 << 20, 5 << 20, 65 << 20 };
enum { NSIZES = sizeof sizes / sizeof sizes[0], MAX_BLOCKS = 512 };

static int blocks_of(size_t size)
{
    return size <= 2048 ? MAX_BLOCKS : size <= 40000 ? 64 : size <= 1 << 20 ? 8 : 2;
}

/* Dirty blocks of `size`, free them, purge, and calloc as many: some reuse
 * the dirty memory, which the kernel never dropped, and every one is zero. */
static void calloc_reuse(size_t size)
{
    void *old[MAX_BLOCKS], *again[MAX_BLOCKS];
    int n = blocks_of(size), reused = 0;
    for (int i = 0; i < n; i++) {
        old[i] = malloc(size);
        REQUIRE(old[i] != NULL, "malloc(%zu) #%d", size, i);
        memset(old[i], 0xA5, size);
    }
    for (int i = 0; i < n; i++)
        free(old[i]);
    malloc_trim(0);
    for (int i = 0; i < n; i++) {
        again[i] = calloc(1, size);
        REQUIRE(again[i] != NULL, "calloc(%zu) #%d", size, i);
        CHECK(is_zero(again[i], size), "calloc(%zu) #%d not zero", size, i);
        for (int j = 0; j < n; j++)
            reused += (uintptr_t)again[i] == (uintptr_t)old[j];
    }
    CHECK(reused > 0, "no calloc(%zu) reused a freed block", size);
    for (int i = 0; i < n; i++)
        free(again[i]);
}

/* Grow a block through every size and shrink it back, contents kept. */
static void realloc_chain(uint32_t seed)
{
    size_t have = sizes[0];
    unsigned char *p = malloc(have);
    REQUIRE(p != NULL, "malloc(%zu)", have);
    fill(p, have, seed);
    for (int step = 1; step < 2 * NSIZES - 1; step++) {
        size_t want = sizes[step < NSIZES ? step : 2 * NSIZES - 2 - step];
        size_t keep = want < have ? want : have;
        p = realloc(p, want);
        REQUIRE(p != NULL, "realloc(%zu)", want);
        CHECK(check_fill(p, keep, seed), "realloc %zu -> %zu lost the contents", have, want);
        fill(p, want, seed);
        have = want;
    }
    free(p);
}

/* Random churn over a table of live blocks, up to 1 MiB each. */
static void *churn(void *arg)
{
    enum { TABLE = 64, OPS = 20000 };
    struct { unsigned char *p; size_t n; uint32_t seed; } t[TABLE] = { 0 };
    uint64_t rng = 0x9E3779B97F4A7C15ULL * ((uintptr_t)arg + 1);
    for (int op = 0; op < OPS; op++) {
        uint64_t r = rng_next(&rng);
        int i = r % TABLE;
        if (t[i].p) {
            CHECK(check_fill(t[i].p, t[i].n, t[i].seed), "a live block of %zu bytes changed", t[i].n);
            free(t[i].p);
            t[i].p = NULL;
            continue;
        }
        size_t n = (r >> 8) % 64 ? 1 + (r >> 16) % 4096 : 1 + (r >> 16) % (1 << 20);
        unsigned char *p = r >> 63 ? calloc(1, n) : malloc(n);
        REQUIRE(p != NULL, "allocating %zu bytes", n);
        if (r >> 63)
            CHECK(is_zero(p, n), "calloc(%zu) not zero under churn", n);
        t[i].p = p;
        t[i].n = n;
        t[i].seed = (uint32_t)r;
        fill(p, n, t[i].seed);
        if (op % 4096 == 0)
            malloc_trim(0);
    }
    for (int i = 0; i < TABLE; i++)
        free(t[i].p);
    return NULL;
}

static int in_child(void *arg)
{
    failures = 0;
    calloc_reuse(2048);
    calloc_reuse(1 << 20);
    churn(arg);
    return failures != 0;
}

static void mode_mixed(void)
{
    long f0 = failed_discards();
    for (int i = 0; i < NSIZES; i++)
        calloc_reuse(sizes[i]);
    CHECK(failed_discards() > f0, "no purge reached the kernel");
    realloc_chain(7);

    enum { THREADS = 4 };
    pthread_t t[THREADS];
    for (uintptr_t i = 0; i < THREADS; i++)
        REQUIRE(pthread_create(&t[i], NULL, churn, (void *)i) == 0, "pthread_create");
    for (int i = 0; i < 4; i++) {
        int rc = fork_and_wait(in_child, (void *)(uintptr_t)(THREADS + i));
        CHECK(rc == 0, "fork child %d: %d", i, rc);
    }
    for (int i = 0; i < THREADS; i++)
        pthread_join(t[i], NULL);
    malloc_trim(0);
}

static void write_past(void *arg)
{
    volatile char *p = arg;
    p[malloc_usable_size(arg)] = 1;
}

/* Without guard markers every huge run still ends in a guard: a fresh run,
 * and one placed again over a freed one. */
static void mode_guard(void)
{
    for (int round = 0; round < 2; round++) {
        char *p = malloc(1 << 20);
        REQUIRE(p != NULL, "malloc");
        memset(p, 1, 1 << 20);
        CHECK(expect_signal(SIGSEGV, write_past, p), "round %d: a write past a huge run did not fault", round);
        free(p);
        malloc_trim(0);
    }
}

/* Slow paths, whose periodic work runs the decay walks. */
static void tick(void)
{
    enum { N = 4096 };
    static void *volatile blocks[N];
    for (int i = 0; i < N; i++) {
        blocks[i] = malloc(48);
        REQUIRE(blocks[i] != NULL, "malloc(48)");
    }
    for (int i = 0; i < N; i++)
        free(blocks[i]);
}

/* A steady workload whose dirty memory is refused at every decay walk. A
 * walk that was refused holds its owner (a class of the arena, the huge
 * tier) off for a second, so over `SPAN_MS` each owner walks a few times,
 * not once per step of the curve or per tick. */
static void mode_decay(int ticking)
{
    enum { SPAN_MS = 2500, SAMPLE_MS = 5, OWNERS = 12 };
    /* The background thread is created from the slow path. */
    for (long t0 = now_ms(); !ticking && bg_threads() == 0;) {
        REQUIRE(now_ms() < t0 + 5000, "no background thread after 5 s of slow paths");
        tick();
        sleep_ms(1);
    }
    /* Dirty memory the loop below never takes back: it grows old. */
    void *burst[8];
    for (int i = 0; i < 8; i++) {
        burst[i] = malloc(1 << 20);
        REQUIRE(burst[i] != NULL, "malloc");
        memset(burst[i], 1, 1 << 20);
    }
    for (int i = 0; i < 8; i++)
        free(burst[i]);
    long f0 = failed_discards(), last = f0, start = now_ms();
    int samples = 0, moved = 0;
    while (now_ms() < start + SPAN_MS) {
        void *a = malloc(2048), *b = malloc(1 << 20);
        REQUIRE(a != NULL && b != NULL, "malloc");
        memset(a, 1, 2048);
        memset(b, 1, 1 << 20);
        free(a);
        free(b);
        if (ticking)
            tick();
        sleep_ms(SAMPLE_MS);
        long f = failed_discards();
        moved += f != last;
        last = f;
        samples++;
    }
    printf("no_madvise: %ld ranges refused, the count moved in %d of %d samples\n", last - f0, moved, samples);
    CHECK(moved > 0, "no decay walk reached the kernel");
    CHECK(moved <= OWNERS * (SPAN_MS / 1000 + 2), "refused memory is retried without a back-off (%d of %d samples)",
          moved, samples);
    calloc_reuse(2048);
    calloc_reuse(1 << 20);
}

int main(int argc, char **argv)
{
    require_challoc();
    REQUIRE(argc == 2, "usage: no_madvise mixed|guard|decay|background");
    if (!getenv(FILTERED))
        refuse_madvise(argv);
    REQUIRE(madvise(NULL, 0, MADV_DONTNEED) == -1 && errno == ENOSYS, "the filter did not hide madvise");
    printf("no_madvise: %s: %s\n", argv[1], challoc_features());
    fflush(stdout);
    CHECK(strstr(challoc_features(), "guard_install=no") != NULL, "guard_install without madvise");
    if (strcmp(argv[1], "mixed") == 0)
        mode_mixed();
    else if (strcmp(argv[1], "guard") == 0)
        mode_guard();
    else if (strcmp(argv[1], "decay") == 0)
        mode_decay(1);
    else if (strcmp(argv[1], "background") == 0)
        mode_decay(0);
    else
        REQUIRE(0, "unknown mode %s", argv[1]);
    return finish("no_madvise");
}
