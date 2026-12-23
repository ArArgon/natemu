// One HVF VM, 4 KiB stage-1 tables, private except in shared-root controls.
#include <Hypervisor/Hypervisor.h>
#include <libkern/OSCacheControl.h>
#include <mach/mach.h>
#include <pthread.h>
#include <pthread/qos.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define CHECK(expr) do { int err = (expr); if (err) { fprintf(stderr, "%s: %#x\n", #expr, err); exit(1); } } while (0)
enum { MAX_CPUS = 16, ROUNDS = 32768, PAGE = 4096, BASE = 0x400000, STRIDE = 64 * PAGE };
static uint8_t *ram;
static unsigned count;
enum { OPS = 6, SAMPLES = 1024, PAGES = 128, DATA = BASE + 3 * STRIDE };
static int distinct, wrong, fixed, solo, stale, peer, global, handoff, shared, other_tag, cnp;
static uint64_t mmfr2;
static atomic_uint ready, last_owner[256];
struct sample { unsigned stable, moves, reused, returns, aba; };
static struct sample samples[MAX_CPUS];

// Code at BASE, lower test VA at BASE+4K, upper test VA at 0xffff800000402000.
// Only shared roots can request CnP. TTBR0 supplies the ASID for both. Each HVC resumes at the
// following instruction. On every fourth return change only the low leaf using local BBM.
extern const char guest_start[], guest_end[];
#define CHASE ".rept 128\n ldr x19, [x19]\n .endr\n cmp x19, x17\n b.ne 9f\n"
#define TIMED "isb\n mrs x20, cntvct_el0\n isb\n" CHASE \
    "isb\n mrs x21, cntvct_el0\n sub x21, x21, x20\n str x21, [x15], #8\n"
__asm__(
    ".text\n.p2align 4\n_guest_start:\n"
    // Query EL1 before touching either TTBR. Never set a reserved CnP bit.
    "cbz x25, 14f\n mrs x0, id_aa64mmfr2_el1\n hvc #5\n14:\n"
    "msr ttbr0_el1, x3\n msr ttbr1_el1, x4\n msr tcr_el1, x5\n"
    "mov x9, #255\n msr mair_el1, x9\n isb\n"
    "mrs x9, sctlr_el1\n orr x9, x9, #1\n orr x9, x9, #4\n orr x9, x9, #4096\n"
    "msr sctlr_el1, x9\n isb\n"
    "mov x2, #0\n"
    "cbnz x13, 2f\n"
    "1: ldr x0, [x6]\n ldr x1, [x7]\n hvc #1\n"
    "add x2, x2, #1\n cbnz x12, 1b\n tst x2, #3\n b.ne 1b\n"
    "str xzr, [x8]\n dsb ishst\n tlbi aside1, x10\n dsb ish\n isb\n"
    "ubfx x9, x2, #2, #5\n add x9, x11, x9, lsl #12\n"
    "str x9, [x8]\n dsb ishst\n isb\n b 1b\n"
    // No HVCs in the measurement loop. Reader warms a dependent cycle of 128 pages, asks
    // the sender for one operation, then times two passes after the completion handshake.
    "2: cmp x13, #2\n b.hi 10f\n b.eq 4f\n mov x19, x17\n"
    "3: " CHASE
    "dsb ish\n add x2, x2, #1\n stlr x2, [x14]\n add x2, x2, #1\n"
    "0: ldar x9, [x14]\n cmp x9, x2\n b.ne 0b\n"
    "bl 12f\n"
    "cmp x2, x16\n b.lo 3b\n b 8f\n"
    // Sender runs barriers only, local ASIDE1 (7/8), ASIDE1IS (7/8), VMALLE1IS in turn.
    "4: mov x22, #0\n mov x23, #8\n lsl x23, x23, #48\n"
    "5: add x2, x2, #1\n"
    "0: ldar x9, [x14]\n cmp x9, x2\n b.ne 0b\n dsb ishst\n"
    "cbz x22, 7f\n cmp x22, #1\n b.ne 6f\n tlbi aside1, x10\n b 7f\n"
    "6: cmp x22, #2\n b.ne 6f\n tlbi aside1, x23\n b 7f\n"
    "6: cmp x22, #3\n b.ne 6f\n tlbi aside1is, x10\n b 7f\n"
    "6: cmp x22, #4\n b.ne 6f\n tlbi aside1is, x23\n b 7f\n"
    "6: tlbi vmalle1is\n"
    "7: dsb ish\n isb\n add x2, x2, #1\n stlr x2, [x14]\n"
    "add x22, x22, #1\n cmp x22, #6\n csel x22, x22, xzr, lo\n cmp x2, x16\n b.lo 5b\n"
    "8: mrs x26, ttbr0_el1\n mrs x27, ttbr1_el1\n mrs x0, cntfrq_el0\n hvc #2\n"
    "9: hvc #3\n"
    // Serialized handoff. Prime (3) starts cold. Readers (4) leave the TLB alone.
    // Both vCPUs keep the same TTBRs throughout the experiment.
    "10: mov x24, x15\n"
    "11: cmp x13, #3\n b.ne 13f\n dsb ishst\n tlbi vmalle1is\n dsb ish\n isb\n"
    "13: mov x15, x24\n mov x19, x17\n bl 12f\n ldp x0, x1, [x24]\n"
    "mrs x26, ttbr0_el1\n mrs x27, ttbr1_el1\n hvc #4\n b 11b\n"
    "12: " TIMED TIMED "ret\n9: hvc #3\n_guest_end:\n");

static uint64_t *page(uint64_t ipa) { return (uint64_t *)(ram + ipa - BASE); }

enum { TRIALS = 2 * 8192 };
static semaphore_t turn[2];
struct reading { size_t start, end; uint64_t first, second; };
static struct reading prime[TRIALS], on_peer[TRIALS], readback[TRIALS];

static void measure(hv_vcpu_t cpu, hv_vcpu_exit_t *reason, int op, struct reading *r) {
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X13, op));
    CHECK(pthread_cpu_number_np(&r->start));
    CHECK(hv_vcpu_run(cpu));
    CHECK(pthread_cpu_number_np(&r->end));
    if (reason->reason != HV_EXIT_REASON_EXCEPTION || reason->exception.syndrome >> 26 != 0x16 ||
        (reason->exception.syndrome & 65535) != 4) exit(3);
    CHECK(hv_vcpu_get_reg(cpu, HV_REG_X0, &r->first));
    CHECK(hv_vcpu_get_reg(cpu, HV_REG_X1, &r->second));
}

static void alternate(unsigned id, hv_vcpu_t cpu, hv_vcpu_exit_t *reason) {
    // Even the self control makes a round trip through the other host thread.
    if (id) CHECK(semaphore_wait(turn[1]));
    for (unsigned i = 0; i < TRIALS; i++) {
        if (!id) {
            measure(cpu, reason, 3, &prime[i]);
            CHECK(semaphore_wait_signal(turn[0], turn[1]));
            measure(cpu, reason, 4, &readback[i]);
        } else {
            if (i % 2) measure(cpu, reason, 4, &on_peer[i]);
            if (i + 1 < TRIALS) CHECK(semaphore_wait_signal(turn[1], turn[0]));
            else CHECK(semaphore_signal(turn[0]));
        }
    }
}

static void *run_cpu(void *arg) {
    unsigned id = (uintptr_t)arg;
    uint64_t root = BASE + (id + 1) * STRIDE;
    uint64_t tag = (uint64_t)(distinct ? 1 + id : 7 + other_tag * id) << 48;
    uint64_t attr = 3 | (3 << 8) | (1 << 10) | (1 << 11); // inner shareable, AF, nG
    uint64_t *l3 = page(root + 3 * PAGE);
    page(root)[0] = (root + PAGE) | 3;
    page(root + 4 * PAGE)[256] = (root + PAGE) | 3;
    page(root + PAGE)[0] = (root + 2 * PAGE) | 3;
    page(root + 2 * PAGE)[2] = (root + 3 * PAGE) | 3;
    l3[0] = BASE | attr;
    l3[1] = (root + (wrong ? 9 : 8) * PAGE) | attr;
    l3[2] = (root + 5 * PAGE) | attr;
    l3[3] = (root + 3 * PAGE) | attr;
    if (peer || handoff) {
        for (unsigned i = 4; i < 29; i++) l3[i] = (BASE + i * PAGE) | attr;
        for (unsigned i = 0; i < PAGES; i++)
            l3[64 + i] = (DATA + i * PAGE) | (global ? attr & ~(1ULL << 11) : attr);
    }
    *page(root + 5 * PAGE) = root + 5 * PAGE;
    for (int i = 8; i < 40; i++) *page(root + i * PAGE) = root + i * PAGE;
    if (shared) root = BASE + STRIDE;
    hv_vcpu_t cpu;
    hv_vcpu_exit_t *reason;
    CHECK(hv_vcpu_create(&cpu, &reason, NULL));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, BASE));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_CPSR, 0x3c5));
    CHECK(hv_vcpu_set_sys_reg(cpu, HV_SYS_REG_SCTLR_EL1, 0x30d00980));
    uint64_t ttbr0 = root | tag | cnp, ttbr1 = (root + 4 * PAGE) | cnp;
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X3, ttbr0));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X4, ttbr1));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X5, 0x2b5103510ULL)); // natemu TCR_BOTH, 8-bit ASIDs
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X6, BASE + PAGE));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X7, 0xffff800000402000ULL));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X8, BASE + 3 * PAGE + 8));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X10, tag));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X11, (root + 8 * PAGE) | attr));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X12, fixed || stale));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X13, peer ? id + 1 : 0));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X14, BASE + 4 * PAGE));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X15, BASE + 5 * PAGE));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X16, 2 * OPS * SAMPLES));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X17, 0xffff800000440000ULL));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X25, shared));
    if (shared) {
        CHECK(hv_vcpu_run(cpu));
        if (reason->reason != HV_EXIT_REASON_EXCEPTION || reason->exception.syndrome >> 26 != 0x16 ||
            (reason->exception.syndrome & 65535) != 5) {
            fprintf(stderr, "MMFR2 read exit=%d esr=%llx\n", reason->reason, reason->exception.syndrome);
            exit(3);
        }
        uint64_t guest;
        CHECK(hv_vcpu_get_reg(cpu, HV_REG_X0, &guest));
        printf("cpu=%u MMFR2 config=%016llx EL1=%016llx CnP=%llu\n", id, mmfr2, guest, guest & 15);
        if ((guest & 15) != (mmfr2 & 15)) exit(3);
    }
    atomic_fetch_add(&ready, 1);
    while (atomic_load(&ready) != count) usleep(100);
    if (handoff) alternate(id, cpu, reason);
    unsigned seen[256] = {0};
    size_t prev = 256, before = 256, during = 256;
    struct sample *s = &samples[id];
    for (unsigned i = 0; !handoff && i < ROUNDS; i++) {
        if (solo && (i % 32 == 0 || i % 32 == 1)) {
            // Encourage a P -> E -> P trip across the remap, with no peer TLBIs in the VM.
            CHECK(pthread_set_qos_class_self_np(i % 32 ? QOS_CLASS_USER_INITIATED : QOS_CLASS_BACKGROUND, 0));
            usleep(100);
        } else if (i % 32 <= 1) {
            // Yield both before the remap and before its first no-maintenance read.
            usleep(50);
        }
        size_t a, b;
        CHECK(pthread_cpu_number_np(&a));
        CHECK(hv_vcpu_run(cpu));
        CHECK(pthread_cpu_number_np(&b));
        if (reason->reason != HV_EXIT_REASON_EXCEPTION || reason->exception.syndrome >> 26 != 0x16) {
            uint64_t pc;
            CHECK(hv_vcpu_get_reg(cpu, HV_REG_PC, &pc));
            fprintf(stderr, "unexpected exit %d esr=%llx pc=%llx\n", reason->reason, reason->exception.syndrome, pc);
            exit(1);
        }
        uint64_t low, high, step;
        CHECK(hv_vcpu_get_reg(cpu, HV_REG_X0, &low));
        CHECK(hv_vcpu_get_reg(cpu, HV_REG_X1, &high));
        CHECK(hv_vcpu_get_reg(cpu, HV_REG_X2, &step));
        if (peer) {
            if ((reason->exception.syndrome & 65535) != 2 || step != 2 * OPS * SAMPLES) exit(3);
            if (!id) printf("counter_hz=%llu\n", low);
            break;
        }
        uint64_t expected = root + (8 + (fixed ? 0 : (i / 4) % 32)) * PAGE;
        if (low != expected || high != root + 5 * PAGE || step != i) {
            fprintf(stderr, "mapping mismatch cpu=%u step=%u/%llu low=%llx/%llx high=%llx/%llx\n",
                    id, i, step, low, expected, high, root + 5 * PAGE);
            exit(2);
        }
        // Sampling only: macOS provides no pinning guarantee between these observations.
        size_t here = a == b && a < 256 ? a : 256;
        if (i % 4 == 3) before = here;
        if (i % 4 == 0) during = here;
        if (!fixed && i > 4 && i % 4 == 1 && here < 256 && here == before &&
            during < 256 && during != here) s->aba++;
        if (a == b && a < 256) {
            s->stable++;
            unsigned old = atomic_exchange(&last_owner[a], id + 1);
            s->reused += old && old != id + 1;
            if (prev != a && prev != 256) {
                s->moves++;
                if (seen[a] && i % 4 && seen[a] != expected) s->returns++;
            }
            seen[a] = expected;
            prev = a;
        }
    }
    if (shared) {
        uint64_t low, high;
        CHECK(hv_vcpu_get_reg(cpu, HV_REG_X26, &low));
        CHECK(hv_vcpu_get_reg(cpu, HV_REG_X27, &high));
        printf("cpu=%u EL1 readback TTBR0=%016llx TTBR1=%016llx\n", id, low, high);
        if (low != ttbr0 || high != ttbr1) exit(3);
    }
    CHECK(hv_vcpu_destroy(cpu));
    return NULL;
}

static int compare(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static void report_handoff(const char *mode) {
    for (unsigned k = 0; k < 2; k++) {
        uint64_t values[6][TRIALS/2];
        unsigned n = 0;
        for (unsigned i = k; i < TRIALS; i += 2) {
            struct reading p = prime[i], b = on_peer[i], r = readback[i];
            if (p.start != p.end || r.start != r.end || p.end != r.start) continue;
            if (k && (b.start != b.end || b.start != p.start)) continue;
            values[0][n] = p.first;
            values[1][n] = p.second;
            values[2][n] = r.first;
            values[3][n] = r.second;
            values[4][n] = b.first;
            values[5][n++] = b.second;
        }
        if (!n) {
            printf("%s %s inconclusive: no sampled same-core trials\n", mode, k ? "ABA" : "AA");
            continue;
        }
        printf("%s %s sampled_same_core=%u/%u ticks[p25,p50,p75] cold warm return1 return2%s",
               mode, k ? "ABA" : "AA", n, TRIALS/2, k ? " peer1 peer2" : "");
        for (unsigned j = 0; j < (k ? 6 : 4); j++) {
            uint64_t *v = values[j];
            qsort(v, n, sizeof(*v), compare);
            if (!v[n/2]) exit(3);
            printf(" %llu,%llu,%llu", v[n/4], v[n/2], v[3*n/4]);
        }
        puts("");
    }
}

static void summarize(const char *mode) {
    const char *names[] = {"barrier", "aside1-7", "aside1-8", "aside1is-7", "aside1is-8", "vmalle1is"};
    uint64_t *times = page(BASE + 5 * PAGE);
    for (unsigned op = 0; op < OPS; op++) {
        printf("%s %s", mode, names[op]);
        for (unsigned pass = 0; pass < 2; pass++) {
            uint64_t values[SAMPLES];
            for (unsigned i = 0; i < SAMPLES; i++)
                values[i] = times[(i * OPS + op) * 2 + pass];
            qsort(values, SAMPLES, sizeof(uint64_t), compare);
            if (!values[SAMPLES/2]) exit(3);
            printf(" pass%u_ticks[p25,p50,p75]=%llu,%llu,%llu", pass + 1,
                   values[SAMPLES/4], values[SAMPLES/2], values[3*SAMPLES/4]);
        }
        puts("");
    }
}

int main(int argc, char **argv) {
    if (argc != 2 || !getenv("TESTKIT_RUN_DIR")) return 1;
    wrong = !strcmp(argv[1], "wrong");
    distinct = !strcmp(argv[1], "distinct");
    uint32_t max;
    CHECK(hv_vm_get_max_vcpu_count(&max));
    fixed = !strcmp(argv[1], "fixed");
    solo = !strcmp(argv[1], "solo");
    stale = !strcmp(argv[1], "stale");
    global = !strcmp(argv[1], "global");
    int cnp_peer = !strcmp(argv[1], "cnp-peer");
    int shared_peer = cnp_peer || !strcmp(argv[1], "shared-peer");
    peer = shared_peer || global || !strcmp(argv[1], "tagged");
    cnp = cnp_peer || !strcmp(argv[1], "cnp7") || !strcmp(argv[1], "cnp8");
    other_tag = !strcmp(argv[1], "private8") || !strcmp(argv[1], "shared8") || !strcmp(argv[1], "cnp8");
    shared = shared_peer || cnp || !strcmp(argv[1], "shared7") || !strcmp(argv[1], "shared8");
    handoff = !peer && (shared || other_tag || !strcmp(argv[1], "private7"));
    if (!wrong && !distinct && !fixed && !solo && !stale && !peer && !handoff && strcmp(argv[1], "same")) return 1;
    count = peer || handoff ? 2 : wrong || stale || solo ? 1 : (max < MAX_CPUS ? max : MAX_CPUS);
    if (max < 2) return 1;
    CHECK(hv_vm_create(NULL));
    if (shared) {
        hv_vcpu_config_t cfg = hv_vcpu_config_create();
        CHECK(hv_vcpu_config_get_feature_reg(cfg, HV_FEATURE_REG_ID_AA64MMFR2_EL1, &mmfr2));
        os_release(cfg);
        if (cnp && (mmfr2 & 15) != 1) {
            CHECK(hv_vm_destroy());
            return 77;
        }
    }
    size_t bytes = (count + 1) * STRIDE + (peer || handoff ? PAGES * PAGE : 0);
    CHECK(posix_memalign((void **)&ram, 16384, bytes));
    memset(ram, 0, bytes);
    if (handoff) for (int i = 0; i < 2; i++)
        CHECK(semaphore_create(mach_task_self(), &turn[i], SYNC_POLICY_FIFO, 0));
    if (peer || handoff) {
        // Odd stride visits every page, with varying line offsets to avoid L1 data set conflicts.
        for (unsigned i = 0; i < PAGES; i++) {
            unsigned j = (i + 53) % PAGES;
            *page(DATA + i * PAGE + i % 32 * 128) = 0xffff800000440000ULL + j * PAGE + j % 32 * 128;
        }
    }
    if (guest_end - guest_start > PAGE) return 1;
    memcpy(ram, guest_start, guest_end - guest_start);
    sys_icache_invalidate(ram, guest_end - guest_start);
    CHECK(hv_vm_map(ram, BASE, bytes, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
    pthread_t threads[MAX_CPUS];
    for (unsigned i = 0; i < count; i++)
        CHECK(pthread_create(&threads[i], NULL, run_cpu, (void *)(uintptr_t)i));
    struct sample sum = {0};
    for (unsigned i = 0; i < count; i++) {
        CHECK(pthread_join(threads[i], NULL));
        sum.stable += samples[i].stable;
        sum.moves += samples[i].moves;
        sum.reused += samples[i].reused;
        sum.returns += samples[i].returns;
        sum.aba += samples[i].aba;
    }
    CHECK(hv_vm_destroy());
    if (handoff) {
        for (int i = 0; i < 2; i++) CHECK(semaphore_destroy(mach_task_self(), turn[i]));
        report_handoff(argv[1]);
    }
    if (peer) summarize(argv[1]);
    free(ram);
    if (peer || handoff) { printf("PASS %s\n", argv[1]); return 0; }
    printf("PASS %s vcpus=%u pairs=%u stable=%u moves=%u owner_changes=%u returns_after_remap=%u aba=%u\n",
           argv[1], count, count * ROUNDS, sum.stable, sum.moves, sum.reused, sum.returns, sum.aba);
    return 0;
}
