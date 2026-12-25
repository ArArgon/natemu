/* live_map: the live-map cases' guest program (tests/devices/run_platform.py): Mac memory appearing in a running guest's PCI
 * window and going away again. The other side is crates/host/src/pci/mapped_testdev.rs (`mail`): requests and answers are
 * words of BAR0, which is mapped memory, so waiting for an answer makes no exit that could hide a missing shadow drop.
 *
 *   live_map check BAR0 WINDOW ROUNDS DROPS    the safety rounds
 *   live_map rate BAR0 WINDOW                  how much unmapping slows the other CPUs' work
 *   live_map move BAR0 WINDOW CONFIG           moves the window to WINDOW + 16 GiB and back through the function's config file
 *   live_map reset BAR0 WINDOW BAR2            fills the table, tries what must be refused, and resets the device
 *   live_map late BAR0 WINDOW BAR2             an unmap that cannot park every CPU in time, then again
 *   live_map lock BAR0 WINDOW                  locked instructions on counters that cross 16 bytes, a page and two mappings
 *   live_map stop BAR0 WINDOW BAR2             ends the run from a device access while an unmap waits for that CPU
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
#include <termios.h>
#include <time.h>
#include <unistd.h>

enum { REQUEST = 0, OP = 1, DONE = 8, RESULT = 9, STALLS = 10 };                     /* words of BAR0 */
enum { RESET = 3, STALL = 4 };                                           /* words of BAR2 */
enum { MAP = 1, EXCHANGE = 2, UNMAP = 3, BEGIN = 4, END = 5, ADD = 6 };
enum part { HALT, READ, MOVS, SWITCH, TIMER, PARTS };
#define PAGE 4096u
#define PAGES 5u                                                         /* a mapping: not a multiple of 16 KiB */
#define LEN (PAGES * PAGE)
#define WORDS (LEN / 8)
#define NEAR (3 * PAGE)                                                  /* the neighbour's offset */
#define SLOTS 24u                                                        /* offsets the rounds move through, 4 KiB apart */
#define MANY 4096u                                                       /* the most mappings a window holds (natemu-abi MAX_LIVE) */
#define SPAN ((2 * MANY + 2) * PAGE)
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

/* What follows: every CPU's thread does `step(cpu, round, k)` for k = 0.. in lockstep; a step that is CPU 0's alone is the others' wait. */
static volatile uint64_t *other, *control;
static int config = -1;
static uint64_t window_at, other_at;
static int steps;
static void (*step)(int cpu, int round, int k);
static void *lockstep(void *arg) {
    int cpu = (int)(intptr_t)arg;
    pin(cpu);
    for (int r = 0; r < rounds; r++) for (int k = 0; k < steps; k++) { meet(); step(cpu, r, k); }
    meet();
    return NULL;
}
static int run_steps(const char *name, int n, int count, void (*f)(int, int, int)) {
    pthread_t t[64];
    rounds = n; steps = count; step = f;
    ask(BEGIN, 0, 0, 0, 0);
    for (int c = 1; c < cpus; c++) if (pthread_create(&t[c], NULL, lockstep, (void *)(intptr_t)c)) die("pthread_create");
    lockstep(NULL);
    for (int c = 1; c < cpus; c++) pthread_join(t[c], NULL);
    ask(END, 0, 0, 0, 0);
    printf("LIVE-DONE %s cpus=%d rounds=%d reads=%llu wrong=%llu\n", name, cpus, n, (unsigned long long)reads, (unsigned long long)wrong);
    return wrong != 0;
}
static void all_words(volatile uint64_t *at, uint64_t seed, int hole, const char *what) {
    for (unsigned k = 0; k < WORDS; k += hole ? 97 : 1) expect(at[k], hole ? ONES : word(seed, k), what, k);
}
static void put(int at, const void *data, size_t n) { if (pwrite(config, data, n, at) != (ssize_t)n) die("config write"); }

/* move: the other CPUs read the old address all the while: its data, then all-ones for good. */
static void move_step(int cpu, int round, int k) {
    volatile uint64_t *from = (round & 1 ? other : window) + NEAR / 8, *to = (round & 1 ? window : other) + NEAR / 8;
    uint64_t at = round & 1 ? window_at : other_at, seed = 0x1234567 + round, last = seed + 1;
    static uint16_t command;
    switch (k) {
    case 0: if (!cpu) { expect(ask(MAP, NEAR, LEN, seed, 0), 0, "map", 0); atomic_store(&unmapped, 0); } break;
    case 1: all_words(from, seed, 0, "before the move"); all_words(to, 0, 1, "where it goes"); break;
    case 2:
        if (cpu) {
            while (!atomic_load(&unmapped)) { uint64_t v = from[7]; if (v != ONES) expect(v, word(seed, 7), "during the move", 7); }
        } else {
            uint32_t low = (uint32_t)at | 0xc, high = (uint32_t)(at >> 32);
            if (pread(config, &command, 2, 4) != 2) die("config read");
            uint16_t off = command & ~2;
            /* Two rounds of four move it in one write, decoding all along: nothing else of the function changes, so only the
             * window's own notice drops the old address's shadows. */
            if (round & 2) {
                put(0x20, &high, 4);
            } else {
                put(4, &off, 2);
                all_words(from, 0, 1, "decoding off");
                put(0x1c, &low, 4);
                put(0x20, &high, 4);
                put(4, &command, 2);
            }
            atomic_store(&unmapped, 1);
        }
        break;
    case 3: all_words(from, 0, 1, "the old address"); all_words(to, seed, 0, "the new address"); break;
    case 4: if (!cpu) { expect(ask(EXCHANGE, NEAR, LEN, seed, last), 0, "the Mac's view", 0); } break;
    case 5: all_words(to, last, 0, "the Mac's data there"); break;
    case 6: if (!cpu) expect(ask(UNMAP, NEAR, LEN, 0, 0), 0, "unmap", 0); break;
    default: all_words(to, 0, 1, "unmapped there"); all_words(from, 0, 1, "and still gone here");
    }
}

/* reset: MANY mappings of 4 KiB, 8 KiB apart. */
static void reset_step(int cpu, int round, int k) {
    uint64_t seed = 0x77 + ((uint64_t)round << 40);
    switch (k) {
    case 0:
        if (cpu) break;
        for (uint64_t i = 0; i < MANY; i++) { uint64_t m = i * 5 % MANY; expect(ask(MAP, m * 2 * PAGE, PAGE, seed + m, 0), 0, "map", m); }
        expect(ask(MAP, 2 * MANY * PAGE, PAGE, 0, 0), 3, "a full table", 0);
        break;
    case 1: case 3:
        for (uint64_t m = 0; m < MANY; m++) {
            uint64_t w = (m + cpu) % 512;
            expect(window[m * 1024 + w], k == 1 ? word(seed + m, w) : ONES, k == 1 ? "one of many" : "after the reset", m);
            if (m % 64 == 0) expect(window[m * 1024 + 512 + w], ONES, "between two", m);
        }
        break;
    case 2:
        if (cpu) break;
        control[RESET] = 1;
        while (control[RESET]) usleep(100);
        break;
    default:
        if (cpu) break;
        expect(ask(MAP, PAGE, 2 * PAGE, seed, 0), 0, "map after the reset", 0);
        expect(ask(MAP, 2 * PAGE, PAGE, seed, 0), 2, "an overlap", 0);
        expect(ask(MAP, 100, PAGE, seed, 0), 1, "a bad range", 0);
        expect(window[512 + 5], word(seed, 5), "map after the reset", 5);
        expect(ask(UNMAP, PAGE, 2 * PAGE, 0, 0), 0, "unmap", 0);
        /* Every CPU has dropped its translations now, and only this one looks again: the others need not be asked. */
        expect(ask(MAP, PAGE, PAGE, seed, 0), 0, "map for this CPU", 0);
        expect(window[512 + 6], word(seed, 6), "map for this CPU", 6);
        expect(ask(UNMAP, PAGE, PAGE, 0, 0), 0, "unmap for this CPU", 0);
        expect(window[512 + 6], ONES, "unmapped for this CPU", 6);
    }
}

/* Until a CPU is in its nth long device access (BAR0 is memory, so the wait makes no exit). */
static void stalled(uint64_t n) { while (mail[STALLS] < n) __builtin_ia32_pause(); }
/* late: CPU 1 sits in a device access that takes 400 ms; an unmap that waits 50 ms must give up and change nothing. */
static void late_step(int cpu, int round, int k) {
    uint64_t seed = 0x99 + round;
    switch (k) {
    case 0: if (!cpu) expect(ask(MAP, NEAR, LEN, seed, 0), 0, "map", 0); break;
    case 1: all_words(window + NEAR / 8, seed, 0, "mapped"); break;
    case 2:
        if (cpu == 1) control[STALL] = 400;
        if (!cpu) { stalled(round + 1); expect(ask(UNMAP, NEAR, LEN, 0, 50), 1, "an unmap that cannot park every CPU", 0); all_words(window + NEAR / 8, seed, 0, "still mapped"); }
        break;
    case 3: all_words(window + NEAR / 8, seed, 0, "still mapped everywhere"); break;
    case 4: if (!cpu) expect(ask(UNMAP, NEAR, LEN, 0, 0), 0, "the unmap again", 0); break;
    default: all_words(window + NEAR / 8, 0, 1, "gone");
    }
}

/* stop: this CPU's device access takes 300 ms and then ends the run, while the unmap CPU 0 asked for waits for it. */
static void *unmapper(void *arg) { pin(0); atomic_store(&waiting, 1); stalled(1); ask(UNMAP, NEAR, LEN, 0, 0); return arg; }
static _Noreturn void stop(void) {
    pthread_t t;
    pin(1);
    expect(ask(MAP, NEAR, LEN, 1, 0), 0, "map", 0);
    printf("LIVE-STOPPING wrong=%llu\nPLATFORM-TRIGGER stop\n", (unsigned long long)wrong);
    tcdrain(1);
    if (pthread_create(&t, NULL, unmapper, NULL)) die("pthread_create");
    while (!atomic_load(&waiting)) sched_yield();
    control[STALL] = 1ull << 32 | 300;
    puts("LIVE-WRONG the run went on");
    exit(1);
}

/* lock: every CPU adds to the same misaligned counters, which cross 16 bytes, a cache line, a page and two mappings. Each adds a
 * value whose halves are equal, so a sum made of two CPUs' halves shows. Then the even CPUs add across 16 bytes, or a page, to one
 * half of a counter while the odd ones add to its other half with instructions that cross nothing: an access let in during a
 * crossing one is lost. Last, the CPUs and the Mac add to one aligned counter. */
#define ADDS 400u
#define MANY_ADDS 200000u
#define ADD4 0x00010001u
#define ADD8 0x0000000100000001ull
static _Atomic int crossing;                                             /* CPUs still making crossing adds */
static _Atomic uint64_t halves;                                          /* adds to one half */
static void lock_step(int cpu, int round, int k) {
    volatile char *at = (volatile char *)window + NEAR;
    volatile uint32_t *in16 = (volatile uint32_t *)(at + 0x10e), *maps = (volatile uint32_t *)(at + LEN - 2);
    volatile uint64_t *line = (volatile uint64_t *)(at + 0x23c), *page = (volatile uint64_t *)(at + PAGE - 4), *both = (volatile uint64_t *)(at + 0x300);
    volatile uint16_t *half16 = (volatile uint16_t *)(at + 0x40e), *halfpage = (volatile uint16_t *)(at + 2 * PAGE - 2);
    const unsigned adders = (cpus + 1) / 2;
    (void)round;
    switch (k) {
    case 0:
        if (cpu) break;
        expect(ask(MAP, NEAR, LEN, 1, 0), 0, "map", 0);
        expect(ask(MAP, NEAR + LEN, LEN, 2, 0), 0, "map the next", 0);
        __asm__ volatile("lock andl $0, %0" : "+m"(*maps) :: "memory", "cc"); /* (a plain store across two mappings stops the VM) */
        *in16 = 0; *line = 0; *page = 0; *both = 0;
        for (int i = 0; i < 2; i++) half16[i] = halfpage[i] = 0;
        atomic_store(&crossing, adders);
        atomic_store(&halves, 0);
        break;
    case 1:
        for (unsigned i = 0; i < ADDS; i++) {
            uint32_t a = ADD4, b = ADD4;
            uint64_t c = ADD8, d = ADD8;
            __asm__ volatile("lock xaddl %0, %1" : "+r"(a), "+m"(*in16) :: "memory", "cc");
            __asm__ volatile("lock xaddl %0, %1" : "+r"(b), "+m"(*maps) :: "memory", "cc");
            __asm__ volatile("lock xaddq %0, %1" : "+r"(c), "+m"(*line) :: "memory", "cc");
            __asm__ volatile("lock xaddq %0, %1" : "+r"(d), "+m"(*page) :: "memory", "cc");
            expect(a >> 16, a & 0xffff, "half a sum across 16 bytes", i);
            expect(b >> 16, b & 0xffff, "half a sum across two mappings", i);
            expect(c >> 32, (uint32_t)c, "half a sum across a cache line", i);
            expect(d >> 32, (uint32_t)d, "half a sum across a page", i);
        }
        break;
    case 2:
        if (cpu & 1) {
            uint64_t n = 0;
            for (; atomic_load(&crossing); n++) __asm__ volatile("lock incw %0\n\tlock incw %1" : "+m"(half16[0]), "+m"(halfpage[1]) :: "memory", "cc");
            atomic_fetch_add(&halves, n);
        } else {
            for (unsigned i = 0; i < ADDS; i++)
                __asm__ volatile("lock addl $0x10000, %0\n\tlock addl $1, %1" : "+m"(*(volatile uint32_t *)half16), "+m"(*(volatile uint32_t *)halfpage) :: "memory", "cc");
            atomic_fetch_sub(&crossing, 1);
        }
        break;
    case 3:
        if (!cpu) ask(ADD, NEAR, 0, MANY_ADDS, 0x300 / 8);
        else for (unsigned i = 0; i < MANY_ADDS; i++) __asm__ volatile("lock incq %0" : "+m"(*both) :: "memory", "cc");
        break;
    default:
        if (cpu) break;
        expect(*in16, ADD4 * ADDS * cpus, "the sum across 16 bytes", 0);
        expect(*maps, ADD4 * ADDS * cpus, "the sum across two mappings", 0);
        expect(*line, ADD8 * ADDS * cpus, "the sum across a cache line", 0);
        expect(*page, ADD8 * ADDS * cpus, "the sum across a page", 0);
        expect(half16[0], (uint16_t)halves, "one half's sum, across 16 bytes", halves);
        expect(half16[1], ADDS * adders, "the crossing sum, across 16 bytes", halves);
        expect(halfpage[1], (uint16_t)halves, "one half's sum, across a page", halves);
        expect(halfpage[0], ADDS * adders, "the crossing sum, across a page", halves);
        expect(*both, (uint64_t)MANY_ADDS * cpus, "the sum with the Mac's", 0);
        expect(ask(UNMAP, NEAR, LEN, 0, 0), 0, "unmap", 0);
        expect(ask(UNMAP, NEAR + LEN, LEN, 0, 0), 0, "unmap the next", 0);
    }
}

int main(int argc, char **argv) {
    if (argc < 4) { fprintf(stderr, "usage: live_map check BAR0 WINDOW ROUNDS DROPS | rate BAR0 WINDOW\n"); return 2; }
    setvbuf(stdout, NULL, _IOLBF, 0);
    cpus = (int)sysconf(_SC_NPROCESSORS_ONLN);
    signal(SIGUSR1, tick);
    int fd = open("/dev/mem", O_RDWR | O_SYNC);
    if (fd < 0) die("/dev/mem");
    mail = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, strtoull(argv[2], NULL, 16));
    window_at = strtoull(argv[3], NULL, 16);
    window = mmap(NULL, SPAN, PROT_READ | PROT_WRITE, MAP_SHARED, fd, window_at);
    if (mail == MAP_FAILED || window == MAP_FAILED) die("mmap /dev/mem");
    pin(0);
    if (!strcmp(argv[1], "rate")) return rate();
    if (!strcmp(argv[1], "lock")) return run_steps("lock", 3, 5, lock_step);
    if (!strcmp(argv[1], "move") && argc == 5) {
        other_at = window_at + (16ull << 30);
        other = mmap(NULL, SPAN, PROT_READ | PROT_WRITE, MAP_SHARED, fd, other_at);
        config = open(argv[4], O_RDWR);
        if (other == MAP_FAILED || config < 0) die("move");
        return run_steps("move", 100, 8, move_step);
    }
    if (argc >= 5 && strcmp(argv[1], "check")) {
        control = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, strtoull(argv[4], NULL, 16));
        if (control == MAP_FAILED) die("mmap control");
        if (!strcmp(argv[1], "reset")) return run_steps("reset", 3, 5, reset_step);
        if (!strcmp(argv[1], "late")) return run_steps("late", 4, 6, late_step);
        if (!strcmp(argv[1], "stop")) stop();
        return 2;
    }
    if (argc != 6) return 2;
    rounds = atoi(argv[4]);
    drops = atoi(argv[5]);
    return check();
}
