// Matched diagnostic for hackbench. The caller is worker zero in every run.
// Each lap sends one token around N pipes. Startup, warmup and exit are untimed.
#define _GNU_SOURCE
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { MAX = 64, WARM = 64 };
static int pipes[MAX][2], n, laps;
static long *switches;

static void check(int ok) {
    if (!ok) { fprintf(stderr, "switch diagnostic failed\n"); _exit(1); }
}
static long now(void) {
    struct timespec ts;
    check(clock_gettime(CLOCK_MONOTONIC_RAW, &ts) == 0);
    return ts.tv_sec * 1000000000L + ts.tv_nsec;
}
static long counts(void) {
    struct rusage u;
    check(getrusage(RUSAGE_THREAD, &u) == 0);
    return u.ru_nvcsw + u.ru_nivcsw;
}
static void send_token(int i, int token) {
    check(write(pipes[i][1], &token, sizeof token) == sizeof token);
}
static void receive(int i, int expected) {
    int token;
    check(read(pipes[i][0], &token, sizeof token) == sizeof token && token == expected);
}
static void *worker(void *arg) {
    int i = (intptr_t)arg;
    long start = 0;
    for (int j = -WARM; j < laps; ++j) {
        if (!j) start = counts();
        receive(i - 1, j);
        send_token(i, j);
    }
    switches[i] = counts() - start;
    // Remain blocked until the timing and profiling window has closed.
    receive(i - 1, laps);
    send_token(i, laps);
    return NULL;
}
static void lap(int j) {
    send_token(0, j);
    receive(n - 1, j);
}

static void measure(const char *kind, int size, int ops, int threads) {
    pthread_t tid;
    pid_t child[MAX];
    long pid = getpid();
    n = size;
    laps = n ? ops / n : 0;
    for (int i = 0; i < n; ++i) check(pipe(pipes[i]) == 0);
    for (intptr_t i = 1; i < n; ++i) {
        if (threads) check(pthread_create(&tid, NULL, worker, (void *)i) == 0);
        else {
            child[i] = fork();
            check(child[i] >= 0);
            if (!child[i]) { worker((void *)i); _exit(0); }
        }
    }
    for (int j = -WARM; j < 0; ++j)
        if (n) lap(j); else check(syscall(SYS_getpid) == pid);
    printf("NATEMU-BENCH-SWITCH begin %s%d\n", kind, n);
    usleep(120000); // quiet margins around the measured loop for host perf snapshots
    long start = counts(), t = now();
    if (n) for (int j = 0; j < laps; ++j) lap(j);
    else for (int j = 0; j < ops; ++j) check(syscall(SYS_getpid) == pid);
    long ns = now() - t, total = counts() - start;
    usleep(120000);
    printf("NATEMU-BENCH-SWITCH end %s%d\n", kind, n);
    if (n) lap(laps);
    for (int i = 1; i < n; ++i) {
        if (threads) check(pthread_join(tid, NULL) == 0);
        else {
            int status;
            check(waitpid(child[i], &status, 0) == child[i] && WIFEXITED(status) && !WEXITSTATUS(status));
        }
        total += switches[i];
    }
    for (int i = 0; i < n; ++i) { close(pipes[i][0]); close(pipes[i][1]); }
    check(ns > 0 && (n < 2 || total > 0));
    printf("NATEMU-BENCH-OUTPUT switch %s%d %d %ld %ld\n", kind, n, ops, ns, total);
}
int main(int argc, char **argv) {
    check(argc == 2);
    int pti = atoi(argv[1]), ops = pti ? 16384 : 65536;
    setbuf(stdout, NULL);
    switches = mmap(NULL, MAX * sizeof(long), PROT_READ | PROT_WRITE,
                    MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    check(switches != MAP_FAILED);
    measure("getpid", 0, pti ? 32768 : 524288, 0);
    measure("pipe", 1, ops, 0);
    measure("thread", 2, ops, 1);
    for (int i = 2; i <= MAX; i *= 2) if (i != 32) measure("process", i, ops, 0);
}
