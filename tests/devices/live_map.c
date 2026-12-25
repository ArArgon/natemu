/* live_map: the live-map cases' guest program (tests/devices/run_platform.py): Mac memory appearing in a running guest's PCI
 * window and going away again. The other side is crates/host/src/pci/mapped_testdev.rs (`mail`): requests and answers are
 * words of BAR0, which is mapped memory, so waiting for an answer makes no exit that could hide a missing shadow drop.
 *
 *   live_map check BAR0 WINDOW ROUNDS DROPS    the safety rounds
 *   live_map rate BAR0 WINDOW                  how much unmapping slows the other CPUs' work
 *
 * check: one thread pinned to each CPU. Each round maps a new object at a new 4 KiB-aligned offset, beside a neighbour that stays
 * for the whole run; every thread reads it; CPU 0 and the Mac write and check each other's patterns; then, while CPU 0 has it
 * unmapped, each other thread plays a part that rotates (enum part). Then every thread reads the hole, which must be all-ones, before
 * anything new is mapped there. DROPS: 0, or the control that breaks the unmap (1: no vCPU drops its shadows, 2: no halted one). */
#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { REQUEST = 0, OP = 1, DONE = 8, RESULT = 9 };                     /* words of BAR0 */
enum { MAP = 1, EXCHANGE = 2, UNMAP = 3, BEGIN = 4, END = 5 };
enum part { HALT, READ, MOVS, SWITCH, TIMER, PARTS };
#define PAGE 4096u
#define PAGES 5u                                                         /* a mapping: not a multiple of 16 KiB */
#define LEN (PAGES * PAGE)
#define WORDS (LEN / 8)
#define NEAR (3 * PAGE)                                                  /* the neighbour's offset */
#define SLOTS 24u                                                        /* offsets the rounds move through, 4 KiB apart */
#define SPAN (NEAR + LEN + (SLOTS + PAGES) * PAGE)
#define ONES (~0ull)
#define MOVS_BYTES (4u << 20)

static volatile uint64_t *mail, *window;
static int cpus;
static _Atomic int phase, waiting, unmapped;
static _Atomic uint64_t wrong, reads, parts_played[PARTS];
static volatile uint64_t *here;                                          /* this round's mapping */
static uint64_t seed_now;

static void die(const char *what) { perror(what); exit(3); }
static uint64_t word(uint64_t seed, uint64_t k) { return seed ^ k * 0x9e3779b97f4a7c15ull; }
static uint64_t now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000000ull + t.tv_nsec; }

static uint64_t ask(uint64_t op, uint64_t offset, uint64_t len, uint64_t seed, uint64_t next) {
    static uint64_t n;
    uint64_t args[] = {op, offset, len, seed, next};
    for (int i = 0; i < 5; i++) mail[OP + i] = args[i];
    atomic_thread_fence(memory_order_seq_cst);
    mail[REQUEST] = ++n;
    while (mail[DONE] != n) __builtin_ia32_pause();
    atomic_thread_fence(memory_order_seq_cst);
    return mail[RESULT];
}

/* Every thread meets here; spinning, but giving the CPU up at times (a CPU may hold a helper process). */
static void meet(void) {
    int p = atomic_load(&phase);
    if (atomic_fetch_add(&waiting, 1) + 1 == cpus) {
        atomic_store(&waiting, 0);
        atomic_fetch_add(&phase, 1);
        return;
    }
    for (unsigned i = 1; atomic_load(&phase) == p; i++) {
        __builtin_ia32_pause();
        if (i % 4096 == 0) sched_yield();
    }
}
static void expect(uint64_t got, uint64_t want, const char *what, uint64_t k) {
    atomic_fetch_add(&reads, 1);
    if (got != want && atomic_fetch_add(&wrong, 1) < 8)
        printf("LIVE-WRONG %s word %llu: %016llx, expected %016llx\n", what, (unsigned long long)k, (unsigned long long)got,
               (unsigned long long)want);
}
static void pin(int cpu) {
    cpu_set_t set;
    CPU_ZERO(&set);
    CPU_SET(cpu, &set);
    if (sched_setaffinity(0, sizeof set, &set)) die("sched_setaffinity");
}
static void tick(int s) { (void)s; }

/* A process on the same CPU answers one byte with one byte: two address-space switches a turn. */
static void partner(int fds[2]) {
    int to[2], from[2];
    if (pipe(to) || pipe(from)) die("pipe");
    pid_t pid = fork();
    if (pid < 0) die("fork");
    if (!pid) {
        char c;
        close(to[1]);
        while (read(to[0], &c, 1) == 1 && write(from[1], &c, 1) == 1) {}
        _exit(0);
    }
    close(to[0]);
    close(from[1]);
    fds[0] = from[0];
    fds[1] = to[1];
}

static void play(enum part part, int fds[2], char *ram, timer_t timer) {
    atomic_fetch_add(&parts_played[part], 1);
    char c = 0;
    const struct itimerspec fast = {{0, 100000}, {0, 100000}}, off = {{0, 0}, {0, 0}};
    if (part == TIMER) timer_settime(timer, 0, &fast, NULL);
    while (!atomic_load(&unmapped)) switch (part) {
        case HALT: { struct timespec t = {0, 3000000}; nanosleep(&t, NULL); break; }
        case READ: { uint64_t v = here[WORDS - 1]; if (v != ONES) expect(v, word(seed_now, WORDS - 1), "during the unmap", WORDS - 1); break; }
        case MOVS: { void *d = ram, *s = ram + MOVS_BYTES; size_t n = MOVS_BYTES; __asm__ volatile("rep movsb" : "+D"(d), "+S"(s), "+c"(n) :: "memory"); break; }
        case SWITCH: if (write(fds[1], &c, 1) != 1 || read(fds[0], &c, 1) != 1) die("partner"); break;
        default: __builtin_ia32_pause();
    }
    if (part == TIMER) timer_settime(timer, 0, &off, NULL);
}

static void round_reads(const char *what, int hole) {
    for (unsigned p = 0; p < PAGES; p++) {
        uint64_t k = p * (PAGE / 8) + p;
        expect(here[k], hole ? ONES : word(seed_now, k), what, k);
    }
}

static int rounds, drops;
static void *helper(void *arg) {
    int cpu = (int)(intptr_t)arg, fds[2];
    pin(cpu);
    partner(fds);
    char *ram = mmap(NULL, 2 * MOVS_BYTES, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (ram == MAP_FAILED) die("mmap ram");
    memset(ram, cpu, 2 * MOVS_BYTES);
    timer_t timer;
    struct sigevent ev = {.sigev_notify = SIGEV_SIGNAL, .sigev_signo = SIGUSR1};
    if (timer_create(CLOCK_MONOTONIC, &ev, &timer)) die("timer_create");
    for (int r = 0; r < rounds; r++) {
        meet();                                                          /* mapped */
        round_reads("new mapping", 0);
        meet();                                                          /* read by all */
        meet();                                                          /* exchanged */
        round_reads("the Mac's pattern", 0);
        meet();
        play((cpu - 1 + r) % PARTS, fds, ram, timer);
        round_reads("hole", 1);
        meet();                                                          /* hole read by all */
    }
    return NULL;
}

static int check(void) {
    uint64_t near_seed = 0x1111111111111111ull, s = 0x5851f42d4c957f2dull, late = 0;
    pthread_t t[64];
    ask(MAP, NEAR, LEN, near_seed, 0);
    ask(BEGIN, 0, 0, 0, 0);
    for (int c = 1; c < cpus; c++) if (pthread_create(&t[c], NULL, helper, (void *)(intptr_t)c)) die("pthread_create");
    uint64_t began = now();
    for (int r = 0; r < rounds; r++) {
        uint64_t offset = NEAR + LEN + (uint64_t)(r * 7 % SLOTS) * PAGE;
        s = s * 6364136223846793005ull + 1442695040888963407ull;
        ask(MAP, offset, LEN, s, 0);
        here = window + offset / 8;
        seed_now = s;
        atomic_store(&unmapped, 0);
        meet();
        for (unsigned k = 0; k < WORDS; k++) expect(here[k], word(s, k), "new mapping (all)", k);
        meet();
        for (unsigned k = 0; k < WORDS; k++) here[k] = word(~s, k);
        late += ask(EXCHANGE, offset, LEN, ~s, s + 1);                   /* the Mac checks ~s, writes s + 1 */
        seed_now = s + 1;
        meet();
        for (unsigned k = 0; k < WORDS; k++) expect(here[k], word(s + 1, k), "the Mac's pattern (all)", k);
        meet();
        for (uint64_t until = now() + 150000; now() < until;) __builtin_ia32_pause(); /* the others start their parts */
        ask(UNMAP, offset, LEN, drops, 0);
        atomic_store(&unmapped, 1);
        round_reads("hole", 1);
        meet();
        for (unsigned p = 0; p < PAGES; p++) expect(window[NEAR / 8 + p * 512 + r % 512], word(near_seed, p * 512 + r % 512), "neighbour", p);
    }
    uint64_t ns = now() - began;
    for (int c = 1; c < cpus; c++) pthread_join(t[c], NULL);
    ask(END, 0, 0, 0, 0);
    printf("LIVE-CHECK cpus=%d rounds=%d reads=%llu wrong=%llu mac_wrong=%llu parts=%llu,%llu,%llu,%llu,%llu ms=%llu\n", cpus, rounds,
           (unsigned long long)reads, (unsigned long long)wrong, (unsigned long long)late, (unsigned long long)parts_played[0],
           (unsigned long long)parts_played[1], (unsigned long long)parts_played[2], (unsigned long long)parts_played[3],
           (unsigned long long)parts_played[4], (unsigned long long)ns / 1000000);
    return wrong || late;
}

/* Work that lives off its translations: loads over 16 MiB, one a page, in a scattered order. */
#define WORK_PAGES 4096u
static struct { _Atomic uint64_t n; char pad[56]; } work[64];
static _Atomic int quit;
static void *worker(void *arg) {
    int cpu = (int)(intptr_t)arg;
    pin(cpu);
    volatile char *m = mmap(NULL, WORK_PAGES * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) die("mmap work");
    for (unsigned i = 0; i < WORK_PAGES; i++) m[i * PAGE] = 1;
    while (!atomic_load(&quit)) {
        unsigned sum = 0;
        for (unsigned i = 0; i < WORK_PAGES; i++) for (unsigned j = 0; j < 32; j++) sum += m[(i * 1597u % WORK_PAGES) * PAGE + j * 64];
        atomic_fetch_add(&work[cpu].n, sum != 0);
    }
    return NULL;
}
static double run_for(uint64_t ns, uint64_t rate, uint64_t *done) {
    uint64_t before = 0, after = 0, t0 = now(), n = 0;
    for (int c = 1; c < cpus; c++) before += work[c].n;
    if (rate) ask(BEGIN, 0, 0, 0, 0);
    while (now() - t0 < ns) {
        if (!rate) { struct timespec t = {0, 1000000}; nanosleep(&t, NULL); continue; }
        ask(MAP, 0, LEN, n, 0);
        expect(window[0], word(n, 0), "rate", 0);
        ask(UNMAP, 0, LEN, 0, 0);
        n++;
        uint64_t due = t0 + n * 1000000000ull / rate, t = now();
        if (due > t) { struct timespec w = {0, (long)(due - t) % 1000000000}; nanosleep(&w, NULL); }
    }
    double s = (now() - t0) / 1e9;
    for (int c = 1; c < cpus; c++) after += work[c].n;
    if (rate) ask(END, 0, 0, 0, rate);
    *done = n;
    return (after - before) / s;
}
static int rate(void) {
    static const uint64_t rates[] = {60, 250, 1000, 4000};
    pthread_t t[64];
    uint64_t n;
    for (int c = 1; c < cpus; c++) if (pthread_create(&t[c], NULL, worker, (void *)(intptr_t)c)) die("pthread_create");
    run_for(2000000000ull, 0, &n);                                       /* warm up */
    for (unsigned i = 0; i < sizeof rates / sizeof *rates; i++) {        /* quiet, busy, quiet: drift shows */
        double a = run_for(1500000000ull, 0, &n), b = run_for(3000000000ull, rates[i], &n);
        uint64_t unused;
        double c = run_for(1500000000ull, 0, &unused);
        printf("LIVE-RATE asked=%llu done=%.0f speed=%.4f quiet_drift=%.4f\n", (unsigned long long)rates[i], n / 3.0, 2 * b / (a + c), c / a);
    }
    atomic_store(&quit, 1);
    for (int c = 1; c < cpus; c++) pthread_join(t[c], NULL);
    return wrong != 0;
}

int main(int argc, char **argv) {
    if (argc < 4) { fprintf(stderr, "usage: live_map check BAR0 WINDOW ROUNDS DROPS | rate BAR0 WINDOW\n"); return 2; }
    setvbuf(stdout, NULL, _IOLBF, 0);
    cpus = (int)sysconf(_SC_NPROCESSORS_ONLN);
    signal(SIGUSR1, tick);
    int fd = open("/dev/mem", O_RDWR | O_SYNC);
    if (fd < 0) die("/dev/mem");
    mail = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, strtoull(argv[2], NULL, 16));
    window = mmap(NULL, SPAN, PROT_READ | PROT_WRITE, MAP_SHARED, fd, strtoull(argv[3], NULL, 16));
    if (mail == MAP_FAILED || window == MAP_FAILED) die("mmap /dev/mem");
    pin(0);
    if (!strcmp(argv[1], "rate")) return rate();
    if (argc != 6) return 2;
    rounds = atoi(argv[4]);
    drops = atoi(argv[5]);
    return check();
}
